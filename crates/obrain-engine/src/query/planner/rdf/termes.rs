//! Les termes RDF que portent les valeurs d'une colonne : les lire, les comparer, les ranger, les
//! rendre. Leur écriture est dans [`crate::query::rdf_valeur`].

use std::cmp::Ordering;

use obrain_common::types::{Date, Duration, Time, Timestamp, Value, ZonedDatetime};
use obrain_core::graph::rdf::{Literal, Term};

use super::decimal::Decimal;
use crate::query::rdf_valeur::{self, Ecrit, XSD};

pub(super) fn en_valeur(terme: &Term) -> Value {
    match terme {
        Term::Iri(iri) => rdf_valeur::iri(iri.as_str()),
        Term::BlankNode(noeud) => rdf_valeur::anonyme(noeud.id()),
        Term::Literal(litteral) => rdf_valeur::litteral(
            litteral.value(),
            Some(litteral.datatype()),
            litteral.language(),
        ),
    }
}

/// Le terme que dit une valeur. `None` : NULL, ou une valeur qui n'est pas un terme (une liste).
pub(super) fn en_terme(valeur: &Value) -> Option<Term> {
    let typee = |texte: String, nom: &str| Some(Term::typed_literal(texte, format!("{XSD}{nom}")));
    match valeur {
        Value::String(texte) => Some(match rdf_valeur::lire(texte) {
            Ecrit::Iri(iri) => Term::iri(iri),
            Ecrit::Anonyme(id) => Term::blank(id),
            Ecrit::Texte(texte) => Term::literal(texte),
            Ecrit::Langue { texte, langue } => Term::lang_literal(texte, langue),
            Ecrit::Type { texte, datatype } => Term::typed_literal(texte, datatype),
        }),
        Value::Int64(n) => Some(Term::Literal(Literal::integer(*n))),
        Value::Float64(x) if x.is_infinite() => {
            typee(if *x > 0.0 { "INF" } else { "-INF" }.to_string(), "double")
        }
        Value::Float64(x) => Some(Term::Literal(Literal::double(*x))),
        Value::Bool(b) => Some(Term::Literal(Literal::boolean(*b))),
        Value::Date(d) => typee(d.to_string(), "date"),
        Value::Time(t) => typee(t.to_string(), "time"),
        Value::Timestamp(t) => typee(t.to_string(), "dateTime"),
        Value::ZonedDatetime(t) => typee(t.to_string(), "dateTime"),
        Value::Duration(d) => typee(d.to_string(), "duration"),
        _ => None,
    }
}

/// La même valeur, sous la seule forme qu'une colonne lui donne : deux termes égaux y sont deux
/// valeurs égales, ce que demandent une jointure, un `DISTINCT` et un `GROUP BY`.
pub(super) fn canonique(valeur: Value) -> Value {
    match &valeur {
        Value::Date(_)
        | Value::Time(_)
        | Value::Timestamp(_)
        | Value::ZonedDatetime(_)
        | Value::Duration(_) => {}
        Value::Float64(x) if !x.is_finite() => {}
        _ => return valeur,
    }
    en_terme(&valeur).map_or(valeur, |terme| en_valeur(&terme))
}

/// Ce que reçoit l'appelant : un nombre, un booléen ou une date si le terme en est un, sinon son
/// texte.
pub(super) fn rendue(valeur: Value) -> Value {
    let Value::String(ecrit) = &valeur else {
        return valeur;
    };
    match rdf_valeur::lire(ecrit) {
        Ecrit::Texte(texte) | Ecrit::Iri(texte) | Ecrit::Langue { texte, .. } => Value::from(texte),
        Ecrit::Anonyme(id) => Value::String(format!("_:{id}").into()),
        Ecrit::Type { texte, datatype } => match Nature::de(&valeur) {
            Nature::Entier(n) => Value::Int64(n),
            // Un double n'a pas toujours assez de chiffres pour un décimal.
            Nature::Decimal(d) => {
                let x = d.en_double();
                if chiffres(texte) > 15 && Decimal::proche(x) != Some(d) {
                    return Value::from(texte);
                }
                Value::Float64(x)
            }
            Nature::Reel(_) if !est_un_double(datatype) && chiffres(texte) > 15 => {
                Value::from(texte)
            }
            Nature::Reel(x) => Value::Float64(x),
            Nature::Booleen(b) => Value::Bool(b),
            Nature::Date(jour, None) => Value::Date(jour),
            // `Value::Date` n'a pas de décalage : le texte le garde.
            Nature::Date(_, Some(_)) => Value::from(texte),
            Nature::Heure(_) => Time::parse(texte.trim()).map_or(Value::from(texte), Value::Time),
            Nature::Instant(t) => match ZonedDatetime::parse(texte.trim()) {
                Some(avec_decalage) => Value::ZonedDatetime(avec_decalage),
                None => Value::Timestamp(t),
            },
            Nature::Duree(d) => Value::Duration(d),
            _ => Value::from(texte),
        },
    }
}

fn est_un_double(datatype: &str) -> bool {
    matches!(datatype.strip_prefix(XSD), Some("double" | "float"))
}

fn chiffres(texte: &str) -> usize {
    texte.bytes().filter(u8::is_ascii_digit).count()
}

/// Ce que vaut un terme, pour qui le compare ou le calcule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Nature<'a> {
    Iri(&'a str),
    Anonyme(&'a str),
    Texte(&'a str),
    /// Un texte, et sa langue.
    Langue(&'a str, &'a str),
    Entier(i64),
    /// Hors de l'intervalle de `i64`. Le texte garde tous les chiffres pour la comparaison.
    GrandEntier(&'a str),
    Decimal(Decimal),
    /// Un double, ou un décimal qui a trop de chiffres pour [`Decimal`].
    Reel(f64),
    Booleen(bool),
    /// Un jour, et le décalage qu'il écrit : `2026-12-23+01:00` n'est pas `2026-12-23+02:00`.
    Date(Date, Option<i32>),
    Heure(Time),
    Instant(Timestamp),
    Duree(Duration),
    /// Un littéral d'un type que le moteur ne connaît pas, ou mal formé : texte, type.
    Autre(&'a str, &'a str),
    /// NULL, ou ce qui n'est pas un terme.
    Rien,
}

impl<'a> Nature<'a> {
    pub(super) fn de(valeur: &'a Value) -> Self {
        match valeur {
            Value::String(ecrit) => match rdf_valeur::lire(ecrit) {
                Ecrit::Iri(iri) => Self::Iri(iri),
                Ecrit::Anonyme(id) => Self::Anonyme(id),
                Ecrit::Texte(texte) => Self::Texte(texte),
                Ecrit::Langue { texte, langue } => Self::Langue(texte, langue),
                Ecrit::Type { texte, datatype } => {
                    Self::d_un_type(texte.trim(), datatype).unwrap_or(Self::Autre(texte, datatype))
                }
            },
            Value::Int64(n) => Self::Entier(*n),
            Value::Float64(x) => Self::Reel(*x),
            Value::Bool(b) => Self::Booleen(*b),
            Value::Date(d) => Self::Date(*d, None),
            Value::Time(t) => Self::Heure(en_utc(*t)),
            Value::Timestamp(t) => Self::Instant(*t),
            Value::ZonedDatetime(t) => Self::Instant(t.as_timestamp()),
            Value::Duration(d) => Self::Duree(*d),
            _ => Self::Rien,
        }
    }

    fn d_un_type(texte: &'a str, datatype: &str) -> Option<Self> {
        Some(match datatype.strip_prefix(XSD)? {
            "decimal" => match Decimal::lire(texte) {
                Some(d) => Self::Decimal(d),
                None => Self::Reel(reel(texte)?),
            },
            "double" | "float" => Self::Reel(reel(texte)?),
            "boolean" => Self::Booleen(booleen(texte)?),
            "date" => {
                let (jour, decalage) = jour_et_decalage(texte)?;
                Self::Date(jour, decalage)
            }
            "time" => Self::Heure(en_utc(Time::parse(texte)?)),
            "dateTime" | "dateTimeStamp" => {
                let (date, heure) = texte.split_once('T')?;
                Self::Instant(Timestamp::from_date_time(
                    Date::parse(date)?,
                    Time::parse(heure)?,
                ))
            }
            "duration" | "dayTimeDuration" | "yearMonthDuration" => {
                Self::Duree(Duration::parse(texte)?)
            }
            "integer" | "long" | "int" | "short" | "byte" | "nonNegativeInteger"
            | "positiveInteger" | "nonPositiveInteger" | "negativeInteger" | "unsignedLong"
            | "unsignedInt" | "unsignedShort" | "unsignedByte" => match texte.parse() {
                Ok(n) => Self::Entier(n),
                Err(_) if ecriture_entiere(texte) => Self::GrandEntier(texte),
                Err(_) => return None,
            },
            _ => return None,
        })
    }

    /// Ce terme est-il un nombre ?
    pub(super) fn est_un_nombre(self) -> bool {
        matches!(
            self,
            Self::Entier(_) | Self::GrandEntier(_) | Self::Decimal(_) | Self::Reel(_)
        )
    }

    /// Le nombre que vaut ce terme. Un texte simple qui en a la forme en vaut un : des données
    /// écrites sans type se comparent ainsi à un nombre.
    pub(super) fn en_nombre(self) -> Option<Nombre> {
        match self {
            Self::Entier(n) => Some(Nombre::Entier(n)),
            // Seul le calcul passe encore en double au-delà de 64 bits.
            Self::GrandEntier(texte) => reel(texte).map(Nombre::Reel),
            Self::Decimal(d) => Some(Nombre::Decimal(d)),
            Self::Reel(x) => Some(Nombre::Reel(x)),
            Self::Texte(texte) => {
                let texte = texte.trim();
                (texte.parse().map(Nombre::Entier).ok()).or_else(|| reel(texte).map(Nombre::Reel))
            }
            _ => None,
        }
    }

    /// La valeur de vérité d'un terme : un nombre non nul, un texte non vide.
    pub(super) fn vrai(self) -> Option<bool> {
        match self {
            Self::Booleen(b) => Some(b),
            Self::Entier(n) => Some(n != 0),
            Self::GrandEntier(_) => Some(true),
            Self::Decimal(d) => Some(!d.est_nul()),
            Self::Reel(x) => Some(x != 0.0 && !x.is_nan()),
            Self::Texte(texte) | Self::Langue(texte, _) => Some(!texte.is_empty()),
            _ => None,
        }
    }

    /// L'ordre de deux termes de même nature. `None` : ils ne se comparent pas.
    pub(super) fn comparer(self, autre: Self) -> Option<Ordering> {
        match (self, autre) {
            (Self::Texte(a), Self::Texte(b)) => Some(a.cmp(b)),
            (Self::Langue(a, l), Self::Langue(b, m)) if l.eq_ignore_ascii_case(m) => Some(a.cmp(b)),
            (Self::Booleen(a), Self::Booleen(b)) => Some(a.cmp(&b)),
            (Self::Date(a, x), Self::Date(b, y)) => Some(debut(a, x).cmp(&debut(b, y))),
            (Self::Heure(a), Self::Heure(b)) => Some(a.cmp(&b)),
            (Self::Instant(a), Self::Instant(b)) => Some(a.cmp(&b)),
            (Self::Duree(a), Self::Duree(b)) => Some(mois_et_temps(a).cmp(&mois_et_temps(b))),
            (Self::GrandEntier(n), b) => comparer_grand_entier(n, b),
            (a, Self::GrandEntier(n)) => comparer_grand_entier(n, a).map(Ordering::reverse),
            (a, b) if a.est_un_nombre() || b.est_un_nombre() => {
                a.en_nombre()?.comparer(b.en_nombre()?)
            }
            _ => None,
        }
    }

    /// Ces deux termes ont-ils la même valeur ? `None` : on ne peut pas le savoir, parce que l'un
    /// n'a pas de valeur, ou que son type est inconnu.
    pub(super) fn egale(self, autre: Self) -> Option<bool> {
        if self == Self::Rien || autre == Self::Rien {
            return None;
        }
        if let Some(ordre) = self.comparer(autre) {
            return Some(ordre.is_eq());
        }
        if self == autre {
            return Some(true);
        }
        let ressource = |nature| matches!(nature, Self::Iri(_) | Self::Anonyme(_));
        let inconnue = |nature| matches!(nature, Self::Autre(..));
        let sait = ressource(self) || ressource(autre) || !(inconnue(self) || inconnue(autre));
        sait.then_some(false)
    }

    /// Le rang de cette nature dans un tri : rien, un nœud anonyme, un IRI, puis les littéraux.
    fn rang(self) -> u8 {
        match self {
            Self::Rien => 0,
            Self::Anonyme(_) => 1,
            Self::Iri(_) => 2,
            Self::Entier(_) | Self::GrandEntier(_) | Self::Decimal(_) | Self::Reel(_) => 3,
            Self::Booleen(_) => 4,
            Self::Date(..) => 5,
            Self::Heure(_) => 6,
            Self::Instant(_) => 7,
            Self::Duree(_) => 8,
            Self::Texte(_) | Self::Langue(..) => 9,
            Self::Autre(..) => 10,
        }
    }

    /// L'ordre de deux termes dans un `ORDER BY`, un `MIN` ou un `MAX`. Il est total : deux termes
    /// qui ne se comparent pas s'y rangent par nature.
    pub(super) fn ranger(self, autre: Self) -> Ordering {
        let rang = self.rang().cmp(&autre.rang());
        rang.then_with(|| match (self, autre) {
            (Self::Iri(a), Self::Iri(b)) | (Self::Anonyme(a), Self::Anonyme(b)) => a.cmp(b),
            (Self::Texte(a) | Self::Langue(a, _), Self::Texte(b) | Self::Langue(b, _)) => {
                let langue = |nature| match nature {
                    Self::Langue(_, langue) => langue,
                    _ => "",
                };
                a.cmp(b).then_with(|| langue(self).cmp(langue(autre)))
            }
            (Self::Autre(a, t), Self::Autre(b, u)) => (t, a).cmp(&(u, b)),
            // Exacte, à la différence de `=` : arrondis, deux décimaux différents égaleraient le
            // même double, et l'ordre ne serait plus total.
            (Self::Decimal(a), Self::Reel(b)) if !b.is_nan() => {
                a.comparer_au_double(b).unwrap_or(Ordering::Equal)
            }
            (Self::Reel(a), Self::Decimal(b)) if !a.is_nan() => {
                (b.comparer_au_double(a)).map_or(Ordering::Equal, Ordering::reverse)
            }
            // Restent deux nombres dont l'un n'en est pas un : NaN vient après les autres.
            (a, b) => a.comparer(b).unwrap_or_else(|| {
                let nan = |nature| matches!(nature, Self::Reel(x) if x.is_nan());
                nan(a).cmp(&nan(b))
            }),
        })
    }
}

/// Un nombre, exact s'il est entier ou décimal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Nombre {
    Entier(i64),
    Decimal(Decimal),
    Reel(f64),
}

impl Nombre {
    pub(super) fn en_double(self) -> f64 {
        match self {
            Self::Entier(n) => n as f64,
            Self::Decimal(d) => d.en_double(),
            Self::Reel(x) => x,
        }
    }

    /// Le même nombre, s'il n'est pas un double.
    pub(super) fn exact(self) -> Option<Decimal> {
        match self {
            Self::Entier(n) => Some(Decimal::entier(n)),
            Self::Decimal(d) => Some(d),
            Self::Reel(_) => None,
        }
    }

    pub(super) fn en_valeur(self) -> Value {
        match self {
            Self::Entier(n) => Value::Int64(n),
            Self::Decimal(d) => {
                rdf_valeur::litteral(&d.to_string(), Some(&format!("{XSD}decimal")), None)
            }
            Self::Reel(x) => Value::Float64(x),
        }
    }

    fn comparer(self, autre: Self) -> Option<Ordering> {
        match (self, autre) {
            (Self::Entier(a), Self::Entier(b)) => Some(a.cmp(&b)),
            (Self::Reel(a), Self::Reel(b)) => a.partial_cmp(&b),
            (Self::Entier(a), Self::Reel(b)) => entier_contre_reel(a, b),
            (Self::Reel(a), Self::Entier(b)) => entier_contre_reel(b, a).map(Ordering::reverse),
            // SPARQL les compare en doubles : `0.1` égale `1e-1`.
            (Self::Decimal(a), Self::Reel(b)) => a.en_double().partial_cmp(&b),
            (Self::Reel(a), Self::Decimal(b)) => a.partial_cmp(&b.en_double()),
            (a, b) => Some(a.exact()?.cmp(&b.exact()?)),
        }
    }
}

const BORNE: f64 = 9_223_372_036_854_775_808.0;

fn ecriture_entiere(texte: &str) -> bool {
    let chiffres = texte.strip_prefix(['+', '-']).unwrap_or(texte);
    !chiffres.is_empty() && chiffres.bytes().all(|b| b.is_ascii_digit())
}

/// `n` déborde de `i64`. Son signe suffit face à tout nombre de cet intervalle.
/// Face à un autre grand entier, comparer les chiffres significatifs, d'abord leur nombre.
fn comparer_grand_entier(n: &str, autre: Nature<'_>) -> Option<Ordering> {
    let negatif = n.starts_with('-');
    let signe = if negatif {
        Ordering::Less
    } else {
        Ordering::Greater
    };
    let comparer = |m: &str| {
        if negatif != m.starts_with('-') {
            return signe;
        }
        let a = n.trim_start_matches(['+', '-', '0']);
        let b = m.trim_start_matches(['+', '-', '0']);
        let ordre = a.len().cmp(&b.len()).then_with(|| a.cmp(b));
        if negatif { ordre.reverse() } else { ordre }
    };
    match autre {
        Nature::GrandEntier(m) => Some(comparer(m)),
        Nature::Texte(m) if ecriture_entiere(m.trim()) => Some(comparer(m.trim())),
        _ => match autre.en_nombre()? {
            Nombre::Entier(_) => Some(signe),
            // Au-delà de 128 bits, il dépasse tout décimal.
            Nombre::Decimal(d) => match Decimal::lire(n) {
                Some(n) => Some(n.cmp(&d)),
                None => Some(signe),
            },
            Nombre::Reel(x) if !x.is_finite() => 0.0_f64.partial_cmp(&x),
            Nombre::Reel(x) if x.abs() < BORNE => Some(signe),
            // À partir de 2^63, chaque double fini est entier. La précision explicite
            // écrit sa valeur exacte, là où `to_string()` en arrondirait la fin.
            Nombre::Reel(x) => Some(comparer(&format!("{x:.0}"))),
        },
    }
}

/// Compare sans arrondir l'entier : l'ordre reste total, ce qu'un tri demande.
fn entier_contre_reel(n: i64, x: f64) -> Option<Ordering> {
    if x.is_nan() {
        return None;
    }
    if x >= BORNE {
        return Some(Ordering::Less);
    }
    if x < -BORNE {
        return Some(Ordering::Greater);
    }
    let entier = x.trunc();
    Some((n.cmp(&(entier as i64))).then(entier.partial_cmp(&x)?))
}

/// Un nombre écrit comme SPARQL les écrit. `f64::from_str` lit aussi « infinity ».
pub(super) fn reel(texte: &str) -> Option<f64> {
    match texte {
        "INF" | "+INF" => Some(f64::INFINITY),
        "-INF" => Some(f64::NEG_INFINITY),
        "NaN" => Some(f64::NAN),
        _ if (texte.bytes()).any(|b| b.is_ascii_alphabetic() && !matches!(b, b'e' | b'E')) => None,
        _ => texte.parse().ok(),
    }
}

pub(super) fn booleen(texte: &str) -> Option<bool> {
    match texte {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Ce que compte une durée : ses mois, puis son temps. Un jour y vaut 24 heures.
fn mois_et_temps(duree: Duration) -> (i64, i128) {
    const JOUR: i128 = 86_400_000_000_000;
    let temps = i128::from(duree.days()) * JOUR + i128::from(duree.nanos());
    (duree.months(), temps)
}

/// Une heure sans décalage se compare aux autres comme si elle était en UTC.
fn en_utc(heure: Time) -> Time {
    match heure.offset_seconds() {
        Some(_) => heure,
        None => heure.with_offset(0),
    }
}

/// L'instant où commence un jour, en secondes : deux `xsd:date` se comparent par lui, comme le
/// veut `op:date-equal`. Un jour sans décalage se compare aux autres comme s'il était en UTC,
/// règle que suivent déjà les heures et les instants. C'est une convention, pas XML Schema, qui
/// ne tranche pas ces cas : `docs/LIMITES-v0.0.1.md`.
fn debut(jour: Date, decalage: Option<i32>) -> i64 {
    i64::from(jour.as_days()) * 86_400 - i64::from(decalage.unwrap_or(0))
}

/// Le jour d'un `xsd:date`, et son décalage en secondes s'il en écrit un : `Z`, `+01:00`.
fn jour_et_decalage(texte: &str) -> Option<(Date, Option<i32>)> {
    let coupe = texte.len().checked_sub(6);
    let (jour, decalage) = match coupe.and_then(|ici| texte.split_at_checked(ici)) {
        _ if texte.ends_with('Z') => (&texte[..texte.len() - 1], Some(0)),
        Some((jour, ecrit)) if ecrit.as_bytes()[3] == b':' => (jour, Some(decalage(ecrit)?)),
        _ => (texte, None),
    };
    Some((Date::parse(jour)?, decalage))
}

/// Le décalage `+01:00` ou `-05:30`, en secondes. Il ne dépasse pas quatorze heures.
fn decalage(ecrit: &str) -> Option<i32> {
    let signe = match ecrit.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (heures, minutes) = ecrit[1..].split_once(':')?;
    let nombre = |chiffres: &str| {
        let deux = chiffres.len() == 2 && chiffres.bytes().all(|b| b.is_ascii_digit());
        deux.then(|| chiffres.parse::<i32>().ok()).flatten()
    };
    let minutes = nombre(heures)? * 60 + nombre(minutes).filter(|minutes| *minutes < 60)?;
    (minutes <= 14 * 60).then_some(signe * minutes * 60)
}

/// Le texte d'un littéral d'où lire une date, ou une heure.
fn texte_temporel(valeur: &Value) -> Option<&str> {
    let Value::String(ecrit) = valeur else {
        return None;
    };
    match rdf_valeur::lire(ecrit) {
        Ecrit::Texte(texte) | Ecrit::Type { texte, .. } => Some(texte.trim()),
        _ => None,
    }
}

/// L'heure d'un terme, telle qu'il l'écrit : celle d'un `xsd:time`, ou d'un `xsd:dateTime`.
pub(super) fn heure(valeur: &Value) -> Option<Time> {
    match valeur {
        Value::Time(heure) => Some(*heure),
        Value::Timestamp(instant) => Some(instant.to_time().with_offset(0)),
        Value::ZonedDatetime(instant) => Some(instant.to_local_time()),
        _ => {
            let texte = texte_temporel(valeur)?;
            Time::parse(texte.split_once('T').map_or(texte, |(_, heure)| heure))
        }
    }
}

/// La date d'un terme, telle qu'il l'écrit : un `xsd:date`, ou celle d'un `xsd:dateTime`.
pub(super) fn date(valeur: &Value) -> Option<Date> {
    match valeur {
        Value::Date(date) => Some(*date),
        Value::Timestamp(instant) => Some(instant.to_date()),
        Value::ZonedDatetime(instant) => Some(instant.to_local_date()),
        _ => {
            let texte = texte_temporel(valeur)?;
            match texte.split_once('T') {
                Some((jour, _)) => Date::parse(jour),
                None => jour_et_decalage(texte).map(|(jour, _)| jour),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typee(texte: &str, nom: &str) -> Value {
        rdf_valeur::litteral(texte, Some(&format!("{XSD}{nom}")), None)
    }

    #[test]
    fn un_terme_survit_a_sa_colonne() {
        for terme in [
            Term::iri("http://ex.org/a"),
            Term::blank("b0"),
            Term::literal("Alix"),
            Term::literal("\u{1}Ihttp://ex.org/a"),
            Term::lang_literal("Alix", "fr"),
            Term::typed_literal("7", format!("{XSD}integer")),
            Term::typed_literal("07", format!("{XSD}integer")),
            Term::typed_literal("1.10", format!("{XSD}decimal")),
            Term::typed_literal("true", format!("{XSD}boolean")),
            Term::typed_literal("2026-12-23", format!("{XSD}date")),
            Term::typed_literal("abc", "http://ex.org/type"),
        ] {
            assert_eq!(en_terme(&en_valeur(&terme)), Some(terme));
        }
        assert_eq!(en_terme(&Value::Null), None);
        assert_eq!(en_terme(&Value::List(vec![].into())), None);
    }

    /// Une date calculée devient le littéral qui la dit.
    #[test]
    fn une_valeur_du_moteur_devient_un_litteral() {
        let instant = Timestamp::from_date_time(
            Date::parse("2026-12-23").unwrap(),
            Time::parse("10:30:00").unwrap(),
        );
        let decalee = ZonedDatetime::parse("2026-12-23T10:30:00+02:00").unwrap();
        for (valeur, type_) in [
            (Value::Float64(1.5), "double"),
            (Value::Date(instant.to_date()), "date"),
            (Value::Time(instant.to_time()), "time"),
            (Value::Timestamp(instant), "dateTime"),
            (Value::ZonedDatetime(decalee), "dateTime"),
            (Value::Duration(Duration::from_days(2)), "duration"),
        ] {
            let Some(Term::Literal(litteral)) = en_terme(&valeur) else {
                panic!("{valeur:?}");
            };
            assert_eq!(litteral.datatype(), format!("{XSD}{type_}"));
            // Il se relit comme la même valeur, dont il est la seule forme.
            let relue = en_valeur(&Term::Literal(litteral));
            assert_eq!(Nature::de(&relue), Nature::de(&valeur));
            assert_eq!(canonique(valeur), relue);
        }
        for (valeur, ecrit) in [(f64::INFINITY, "INF"), (f64::NEG_INFINITY, "-INF")] {
            assert_eq!(canonique(Value::Float64(valeur)), typee(ecrit, "double"));
            assert_eq!(rendue(typee(ecrit, "double")), Value::Float64(valeur));
        }
        assert_eq!(canonique(Value::Float64(f64::NAN)), typee("NaN", "double"));
        for deja in [
            Value::Null,
            Value::Int64(1),
            Value::Float64(0.5),
            Value::from("a"),
        ] {
            assert_eq!(canonique(deja.clone()), deja);
        }
    }

    #[test]
    fn l_appelant_recoit_des_valeurs_ordinaires() {
        for (terme, attendue) in [
            (
                rdf_valeur::iri("http://ex.org/a"),
                Value::from("http://ex.org/a"),
            ),
            (rdf_valeur::anonyme("b0"), Value::from("_:b0")),
            (
                rdf_valeur::litteral("Alix", None, Some("fr")),
                Value::from("Alix"),
            ),
            (typee("07", "integer"), Value::Int64(7)),
            (typee("7", "byte"), Value::Int64(7)),
            (typee("1.10", "decimal"), Value::Float64(1.1)),
            (typee("INF", "double"), Value::Float64(f64::INFINITY)),
            (typee("1", "boolean"), Value::Bool(true)),
            (
                typee("2026-12-23", "date"),
                Value::Date(Date::parse("2026-12-23").unwrap()),
            ),
            // `Value::Date` perdrait le décalage.
            (typee("2026-12-23Z", "date"), Value::from("2026-12-23Z")),
            (
                typee("2026-12-23+01:00", "date"),
                Value::from("2026-12-23+01:00"),
            ),
            (
                typee("P1D", "duration"),
                Value::Duration(Duration::from_days(1)),
            ),
            (typee("abc", "integer"), Value::from("abc")),
            (typee("infinity", "double"), Value::from("infinity")),
            // Un double en perdrait des chiffres.
            (
                typee("123456789012345678.5", "decimal"),
                Value::from("123456789012345678.5"),
            ),
            (
                typee("99999999999999999999", "integer"),
                Value::from("99999999999999999999"),
            ),
            (Value::Null, Value::Null),
        ] {
            assert_eq!(rendue(terme), attendue);
        }
        let heure = |texte: &str| rendue(typee(texte, "time"));
        assert!(matches!(heure("10:30:00"), Value::Time(t) if t.offset_seconds().is_none()));
        let instant = |texte: &str| rendue(typee(texte, "dateTime"));
        assert!(matches!(
            instant("2026-12-23T10:30:00"),
            Value::Timestamp(_)
        ));
        let Value::ZonedDatetime(decalee) = instant("2026-12-23T10:30:00+02:00") else {
            panic!("le décalage est perdu");
        };
        assert_eq!(decalee.offset_seconds(), 7200);
    }

    #[test]
    fn deux_termes_se_comparent_par_leur_valeur() {
        use Ordering::{Equal, Greater, Less};
        let langue = |texte: &str, langue: &str| rdf_valeur::litteral(texte, None, Some(langue));
        for (a, b, ordre, egaux) in [
            (Value::Int64(7), Value::Int64(10), Some(Less), Some(false)),
            (
                Value::Int64(5),
                typee("5.0", "decimal"),
                Some(Equal),
                Some(true),
            ),
            (
                typee("5.5", "decimal"),
                Value::Int64(5),
                Some(Greater),
                Some(false),
            ),
            // Des données sans type.
            (
                Value::from("80"),
                Value::Int64(9),
                Some(Greater),
                Some(false),
            ),
            (Value::from("80"), Value::from("9"), Some(Less), Some(false)),
            (Value::from("abc"), Value::Int64(9), None, Some(false)),
            (
                langue("a", "fr"),
                langue("b", "FR"),
                Some(Less),
                Some(false),
            ),
            (langue("a", "fr"), langue("a", "en"), None, Some(false)),
            (langue("a", "fr"), Value::from("a"), None, Some(false)),
            (
                typee("true", "boolean"),
                typee("0", "boolean"),
                Some(Greater),
                Some(false),
            ),
            (
                typee("2026-01-02", "date"),
                typee("2026-01-10", "date"),
                Some(Less),
                Some(false),
            ),
            // Deux jours se comparent par l'instant où ils commencent : celui de `+01:00` commence
            // une heure après celui de `+02:00`.
            (
                typee("2026-12-23+01:00", "date"),
                typee("2026-12-23+02:00", "date"),
                Some(Greater),
                Some(false),
            ),
            (
                typee("2026-12-23Z", "date"),
                typee("2026-12-23+00:00", "date"),
                Some(Equal),
                Some(true),
            ),
            (
                typee("2026-12-24+14:00", "date"),
                typee("2026-12-23-10:00", "date"),
                Some(Equal),
                Some(true),
            ),
            // Sans décalage, un jour se compare comme s'il était en UTC.
            (
                typee("2026-12-23", "date"),
                typee("2026-12-23Z", "date"),
                Some(Equal),
                Some(true),
            ),
            (
                typee("2026-12-23", "date"),
                typee("2026-12-23+01:00", "date"),
                Some(Greater),
                Some(false),
            ),
            (
                Value::Date(Date::parse("2026-12-23").unwrap()),
                typee("2026-12-23-01:00", "date"),
                Some(Less),
                Some(false),
            ),
            // Le 23 à `+14:00` commence avant le 22 à `-11:00`.
            (
                typee("2026-12-23+14:00", "date"),
                typee("2026-12-22-11:00", "date"),
                Some(Less),
                Some(false),
            ),
            // Un décalage mal écrit ne fait pas une date : on ne sait pas les comparer.
            (
                typee("2026-12-23+25:00", "date"),
                typee("2026-12-23+26:00", "date"),
                None,
                None,
            ),
            (
                typee("2026-01-02T10:00:00+02:00", "dateTime"),
                typee("2026-01-02T08:00:00Z", "dateTime"),
                Some(Equal),
                Some(true),
            ),
            // Sans décalage, une heure et un instant se comparent aussi comme s'ils étaient en
            // UTC. Ces quatre couples sont de ceux que XML Schema laisse sans ordre : quatorze
            // heures au plus les séparent.
            (
                typee("09:00:00", "time"),
                typee("09:00:00Z", "time"),
                Some(Equal),
                Some(true),
            ),
            (
                typee("09:00:00", "time"),
                typee("10:00:00+02:00", "time"),
                Some(Greater),
                Some(false),
            ),
            (
                typee("2026-12-23T10:00:00", "dateTime"),
                typee("2026-12-23T11:00:00+01:00", "dateTime"),
                Some(Equal),
                Some(true),
            ),
            (
                typee("2026-12-23T10:00:00", "dateTime"),
                typee("2026-12-23T10:00:00+01:00", "dateTime"),
                Some(Greater),
                Some(false),
            ),
            (
                typee("P1D", "duration"),
                typee("PT25H", "duration"),
                Some(Less),
                Some(false),
            ),
            (
                typee("P1D", "duration"),
                typee("PT24H", "dayTimeDuration"),
                Some(Equal),
                Some(true),
            ),
            (
                rdf_valeur::iri("http://e/a"),
                rdf_valeur::iri("http://e/a"),
                None,
                Some(true),
            ),
            (
                rdf_valeur::iri("http://e/a"),
                Value::from("http://e/a"),
                None,
                Some(false),
            ),
            (
                rdf_valeur::anonyme("a"),
                typee("a", "inconnu"),
                None,
                Some(false),
            ),
            // Le même terme, d'un type inconnu : oui. Deux termes différents : on ne sait pas.
            (
                typee("a", "inconnu"),
                typee("a", "inconnu"),
                None,
                Some(true),
            ),
            (typee("a", "inconnu"), typee("b", "inconnu"), None, None),
            (typee("a", "inconnu"), Value::Int64(1), None, None),
            (Value::Null, Value::Int64(1), None, None),
            (Value::Null, Value::Null, None, None),
            (Value::Float64(f64::NAN), Value::Int64(1), None, Some(false)),
        ] {
            let (a, b) = (Nature::de(&a), Nature::de(&b));
            assert_eq!(a.comparer(b), ordre, "{a:?} {b:?}");
            assert_eq!(b.comparer(a), ordre.map(Ordering::reverse), "{b:?} {a:?}");
            assert_eq!(a.egale(b), egaux, "{a:?} {b:?}");
            assert_eq!(b.egale(a), egaux, "{b:?} {a:?}");
        }
    }

    #[test]
    fn les_entiers_hors_de_i64_gardent_tous_leurs_chiffres() {
        use Ordering::{Equal, Greater, Less};
        let entier = |texte: &str| typee(texte, "integer");
        let grand = entier("9223372036854775809");
        let immense = entier(&"9".repeat(400));
        for (a, b, ordre) in [
            (grand.clone(), entier("+009223372036854775809"), Equal),
            (grand.clone(), entier("9223372036854775808"), Greater),
            (grand.clone(), Value::from("9223372036854775808"), Greater),
            (grand.clone(), Value::Int64(i64::MAX), Greater),
            (grand.clone(), Value::Float64(BORNE), Greater),
            (entier("9223372036854775808"), Value::Float64(BORNE), Equal),
            (entier("-9223372036854775809"), Value::Int64(i64::MIN), Less),
            (entier("-9223372036854775809"), Value::Float64(-BORNE), Less),
            (entier("-9223372036854775809"), grand.clone(), Less),
            (
                entier("-9223372036854775810"),
                entier("-09223372036854775809"),
                Less,
            ),
            (immense.clone(), Value::Float64(f64::INFINITY), Less),
            (immense, Value::Float64(f64::MAX), Greater),
        ] {
            let (a, b) = (Nature::de(&a), Nature::de(&b));
            assert_eq!(a.comparer(b), Some(ordre), "{a:?} {b:?}");
            assert_eq!(b.comparer(a), Some(ordre.reverse()));
            assert_eq!(a.egale(b), Some(ordre.is_eq()));
        }
        for texte in ["", "+", "--9223372036854775809", "9223372036854775809x"] {
            assert!(!Nature::de(&entier(texte)).est_un_nombre());
        }
        assert_eq!(Nature::de(&grand).vrai(), Some(true));
        assert_eq!(Nature::de(&grand).en_nombre(), Some(Nombre::Reel(BORNE)));
    }

    /// Un tri panique si son ordre se contredit : chaque triplet de termes le vérifie.
    #[test]
    fn l_ordre_d_un_tri_est_total() {
        let grand = 9_007_199_254_740_992_i64;
        let termes = [
            Value::Null,
            rdf_valeur::anonyme("a"),
            rdf_valeur::iri("http://e/a"),
            rdf_valeur::iri("http://e/b"),
            Value::Float64(f64::NEG_INFINITY),
            Value::Int64(-1),
            Value::Float64(-0.5),
            Value::Int64(0),
            Value::Float64(-0.0),
            Value::Int64(grand),
            Value::Float64(grand as f64),
            Value::Int64(grand + 1),
            Value::Int64(i64::MAX),
            Value::Float64(i64::MAX as f64),
            Value::Float64(f64::NAN),
            Value::Bool(false),
            typee("2026-12-23", "date"),
            typee("2026-12-23+01:00", "date"),
            typee("2026-12-23-01:00", "date"),
            typee("09:00:00", "time"),
            typee("10:00:00+02:00", "time"),
            typee("08:30:00Z", "time"),
            typee("2026-12-23T10:00:00", "dateTime"),
            typee("P1D", "duration"),
            Value::from("a"),
            rdf_valeur::litteral("a", None, Some("en")),
            rdf_valeur::litteral("a", None, Some("fr")),
            Value::from("b"),
            typee("a", "inconnu"),
            typee("b", "inconnu"),
            typee("-9223372036854775809", "integer"),
            typee("9223372036854775808", "integer"),
            typee("9223372036854775809", "integer"),
        ];
        let natures: Vec<Nature> = termes.iter().map(Nature::de).collect();
        for a in &natures {
            assert_eq!(a.ranger(*a), Ordering::Equal, "{a:?}");
            for b in &natures {
                assert_eq!(a.ranger(*b), b.ranger(*a).reverse(), "{a:?} {b:?}");
                for c in &natures {
                    if a.ranger(*b).is_le() && b.ranger(*c).is_le() {
                        assert!(a.ranger(*c).is_le(), "{a:?} {b:?} {c:?}");
                    }
                }
            }
        }
        let range = |a: usize, b: usize| natures[a].ranger(natures[b]);
        assert_eq!(range(9, 10), Ordering::Equal);
        assert_eq!(range(10, 11), Ordering::Less);
        // Le jour de `+01:00` commence avant celui sans décalage, celui de `-01:00` après.
        assert_eq!(
            (range(17, 16), range(16, 18)),
            (Ordering::Less, Ordering::Less)
        );
        // Sans valeur, puis un nœud anonyme, un IRI, un littéral.
        assert!((0..4).all(|i| range(i, i + 1).is_lt()));
    }

    /// Le témoin de la revue de #578 : deux jours de décalages différents ne sont pas égaux, et
    /// un décalage ne s'écrit que `Z` ou `±hh:mm`, quatorze heures au plus.
    #[test]
    fn un_jour_garde_son_decalage() {
        let jour = Date::parse("2026-12-23").unwrap();
        let (a, b) = (
            typee("2026-12-23+01:00", "date"),
            typee("2026-12-23+02:00", "date"),
        );
        assert_ne!(Nature::de(&a).egale(Nature::de(&b)), Some(true));
        for (texte, decalage) in [
            ("2026-12-23", Some(None)),
            ("2026-12-23Z", Some(Some(0))),
            ("2026-12-23+01:00", Some(Some(3_600))),
            ("2026-12-23-05:30", Some(Some(-19_800))),
            ("2026-12-23+14:00", Some(Some(50_400))),
            ("2026-12-23+14:01", None),
            ("2026-12-23+01:60", None),
            ("2026-12-23+1:00", None),
            ("2026-12-23+0100", None),
            ("2026-12-23 01:00", None),
            ("2026-12-23é01:00", None),
            ("2026-12-23+aa:00", None),
            ("2026-12-23+01:bb", None),
            ("2026-13-01Z", None),
            ("Z", None),
        ] {
            let attendue = match decalage {
                Some(decalage) => Nature::Date(jour, decalage),
                None => Nature::Autre(texte, "http://www.w3.org/2001/XMLSchema#date"),
            };
            assert_eq!(Nature::de(&typee(texte, "date")), attendue, "{texte}");
        }
        assert_eq!(
            Nature::de(&typee("-0044-03-15Z", "date")),
            Nature::Date(Date::parse("-0044-03-15").unwrap(), Some(0))
        );
    }

    #[test]
    fn une_valeur_de_verite() {
        for (valeur, attendue) in [
            (Value::Bool(false), Some(false)),
            (Value::Int64(2), Some(true)),
            (Value::Float64(0.0), Some(false)),
            (Value::Float64(f64::NAN), Some(false)),
            (Value::from(""), Some(false)),
            (rdf_valeur::litteral("a", None, Some("fr")), Some(true)),
            (rdf_valeur::iri("http://e/a"), None),
            (typee("2026-12-23", "date"), None),
            (Value::Null, None),
        ] {
            assert_eq!(Nature::de(&valeur).vrai(), attendue, "{valeur:?}");
        }
    }

    #[test]
    fn une_date_se_lit_la_ou_elle_est_ecrite() {
        let instant = typee("2026-12-23T23:30:15+02:00", "dateTime");
        assert_eq!(date(&instant).unwrap().day(), 23);
        assert_eq!(heure(&instant).unwrap().hour(), 23);
        assert_eq!(heure(&instant).unwrap().offset_seconds(), Some(7200));
        assert_eq!(date(&typee("2026-12-23-05:00", "date")).unwrap().day(), 23);
        assert_eq!(heure(&typee("08:05:00", "time")).unwrap().minute(), 5);
        assert_eq!(date(&Value::from("2026-12-23")).unwrap().year(), 2026);
        let decalee = ZonedDatetime::parse("2026-12-23T23:30:00+02:00").unwrap();
        for valeur in [
            Value::ZonedDatetime(decalee),
            Value::Timestamp(decalee.as_timestamp()),
        ] {
            assert_eq!(date(&valeur).unwrap().day(), 23);
            assert!([21, 23].contains(&heure(&valeur).unwrap().hour()));
        }
        assert_eq!(date(&Value::Date(Date::from_days(0))).unwrap().year(), 1970);
        assert_eq!(
            heure(&Value::Time(Time::from_hms(1, 2, 3).unwrap()))
                .unwrap()
                .second(),
            3
        );
        for sans in [Value::Int64(1), rdf_valeur::iri("2026-12-23"), Value::Null] {
            assert_eq!((date(&sans), heure(&sans)), (None, None));
        }
    }
}
