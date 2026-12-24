//! Un `xsd:decimal`, exact : `0.1 + 0.2` y vaut `0.3` (obrain#592).

use std::cmp::Ordering;
use std::fmt;

/// Plus de chiffres après la virgule ne tiendraient pas dans un `i128`.
const ECHELLE_MAX: u32 = 38;

/// `mantisse / 10^echelle`, sous sa forme la plus courte : deux décimaux égaux sont les mêmes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Decimal {
    mantisse: i128,
    echelle: u32,
}

impl Decimal {
    /// `None` : il ne tient pas dans 38 chiffres.
    pub(super) fn new(mut mantisse: i128, mut echelle: u32) -> Option<Self> {
        while echelle > 0 && mantisse % 10 == 0 {
            mantisse /= 10;
            echelle -= 1;
        }
        (echelle <= ECHELLE_MAX).then_some(Self { mantisse, echelle })
    }

    pub(super) fn entier(n: impl Into<i128>) -> Self {
        Self {
            mantisse: n.into(),
            echelle: 0,
        }
    }

    /// Lit `-12.50`, `.5` ou `3.` ; ni exposant, ni `INF`. `None` aussi s'il a trop de chiffres.
    pub(super) fn lire(texte: &str) -> Option<Self> {
        let (negatif, chiffres) = match texte.as_bytes().first()? {
            b'-' => (true, &texte[1..]),
            b'+' => (false, &texte[1..]),
            _ => (false, texte),
        };
        let (entiers, decimales) = chiffres.split_once('.').unwrap_or((chiffres, ""));
        if entiers.is_empty() && decimales.is_empty() {
            return None;
        }
        let decimales_utiles = decimales.trim_end_matches('0');
        let mut mantisse = 0_i128;
        for octet in entiers.bytes().chain(decimales_utiles.bytes()) {
            let chiffre = octet.is_ascii_digit().then(|| i128::from(octet - b'0'))?;
            mantisse = mantisse.checked_mul(10)?.checked_add(chiffre)?;
        }
        let mantisse = if negatif { -mantisse } else { mantisse };
        Self::new(mantisse, u32::try_from(decimales_utiles.len()).ok()?)
    }

    /// Le décimal qu'écrit un double, au plus près. `None` : il est trop grand, ou n'est pas un
    /// nombre fini. Trop petit, il s'arrondit à la dernière décimale.
    pub(super) fn proche(x: f64) -> Option<Self> {
        if !x.is_finite() {
            return None;
        }
        Self::lire(&x.to_string()).or_else(|| Self::lire(&format!("{x:.38}")))
    }

    pub(super) fn en_double(self) -> f64 {
        // Deux doubles exacts, et une seule division : l'arrondi est le bon.
        const EXACT: i128 = 1 << 53;
        if (-EXACT..=EXACT).contains(&self.mantisse) && self.echelle <= 22 {
            return self.mantisse as f64 / 10_f64.powi(self.echelle as i32);
        }
        self.to_string().parse().unwrap_or(f64::NAN)
    }

    pub(super) fn est_nul(self) -> bool {
        self.mantisse == 0
    }

    /// Sa partie entière, vers zéro.
    pub(super) fn tronque(self) -> i128 {
        self.mantisse / puissance(self.echelle)
    }

    pub(super) fn oppose(self) -> Option<Self> {
        Self::new(self.mantisse.checked_neg()?, self.echelle)
    }

    /// Le plus grand entier qui ne le dépasse pas.
    pub(super) fn plancher(self) -> Self {
        Self::entier(self.mantisse.div_euclid(puissance(self.echelle)))
    }

    /// Le plus petit entier qui l'atteint.
    pub(super) fn plafond(self) -> Self {
        let plancher = self.plancher();
        Self::entier(plancher.mantisse + i128::from(plancher != self))
    }

    /// L'entier le plus proche ; à égale distance, vers le haut.
    pub(super) fn arrondi(self) -> Self {
        let unite = puissance(self.echelle);
        let plancher = self.mantisse.div_euclid(unite);
        let reste = self.mantisse.rem_euclid(unite);
        // `reste < unite <= 10^38` : le double pourrait déborder, pas la différence.
        let monte = self.echelle > 0 && reste >= unite - reste;
        Self::entier(plancher + i128::from(monte))
    }

    pub(super) fn plus(self, autre: Self) -> Option<Self> {
        let echelle = self.echelle.max(autre.echelle);
        let a_l_echelle = |d: Self| d.mantisse.checked_mul(puissance(echelle - d.echelle));
        Self::new(
            a_l_echelle(self)?.checked_add(a_l_echelle(autre)?)?,
            echelle,
        )
    }

    pub(super) fn fois(self, autre: Self) -> Option<Self> {
        Self::new(
            self.mantisse.checked_mul(autre.mantisse)?,
            self.echelle + autre.echelle,
        )
    }

    /// Le quotient, s'il s'écrit exactement. `autre` n'est pas nul.
    pub(super) fn divise_par(self, autre: Self) -> Option<Self> {
        // Il ne s'écrit exactement que si le diviseur, privé de ses 2 et de ses 5, tombe juste.
        let mut reste = autre.mantisse;
        for facteur in [2, 5] {
            while reste % facteur == 0 {
                reste /= facteur;
            }
        }
        if self.mantisse % reste != 0 {
            return None;
        }
        let mut mantisse = self.mantisse.checked_mul(puissance(autre.echelle))?;
        let mut echelle = self.echelle;
        while mantisse % autre.mantisse != 0 {
            mantisse = mantisse.checked_mul(10)?;
            echelle += 1;
        }
        Self::new(mantisse / autre.mantisse, echelle)
    }

    /// Compare au double, sans arrondir aucun des deux. `None` : ce n'est pas un nombre.
    pub(super) fn comparer_au_double(self, x: f64) -> Option<Ordering> {
        /// Au-delà, tout double dépasse tout décimal.
        const BORNE: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
        if x.is_nan() {
            return None;
        }
        if x.abs() >= BORNE {
            return 0.0_f64.partial_cmp(&x);
        }
        let entiers = self.tronque().cmp(&(x.trunc() as i128));
        if entiers.is_ne() {
            return Some(entiers);
        }
        // Même partie entière : restent les décimales. Un double en a 1 074 au plus, que
        // cette écriture donne toutes ; zéro se compare par son signe.
        let decimales = |ecrit: &str| -> (bool, String) {
            let (_, apres) = ecrit.split_once('.').unwrap_or((ecrit, ""));
            let apres = apres.trim_end_matches('0').to_string();
            (ecrit.starts_with('-') && !apres.is_empty(), apres)
        };
        let ((a_negatif, a), (b_negatif, b)) = (
            decimales(&self.to_string()),
            decimales(&format!("{x:.1074}")),
        );
        Some(match (a_negatif, b_negatif) {
            (false, false) => a.cmp(&b),
            (true, true) => b.cmp(&a),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
        })
    }
}

fn puissance(n: u32) -> i128 {
    10_i128.pow(n)
}

impl Ord for Decimal {
    fn cmp(&self, autre: &Self) -> Ordering {
        // Les décimales de l'un et de l'autre, à la même échelle : moins de 10^38.
        let echelle = self.echelle.max(autre.echelle);
        let decimales =
            |d: &Self| d.mantisse % puissance(d.echelle) * puissance(echelle - d.echelle);
        (self.tronque().cmp(&autre.tronque())).then_with(|| decimales(self).cmp(&decimales(autre)))
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, autre: &Self) -> Option<Ordering> {
        Some(self.cmp(autre))
    }
}

/// La forme canonique de XML Schema : au moins un chiffre de chaque côté du point.
impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let signe = if self.mantisse < 0 { "-" } else { "" };
        let unite = puissance(self.echelle).unsigned_abs();
        let valeur = self.mantisse.unsigned_abs();
        let largeur = self.echelle.max(1) as usize;
        write!(f, "{signe}{}.{:0largeur$}", valeur / unite, valeur % unite)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(texte: &str) -> Decimal {
        Decimal::lire(texte).unwrap_or_else(|| panic!("{texte}"))
    }

    #[test]
    fn un_decimal_se_lit_et_s_ecrit_sous_une_seule_forme() {
        for (lu, ecrit) in [
            ("1.10", "1.1"),
            ("+007", "7.0"),
            (".5", "0.5"),
            ("3.", "3.0"),
            ("-0.050", "-0.05"),
            ("-0", "0.0"),
            (
                "0.00000000000000000000000000000000000001",
                "0.00000000000000000000000000000000000001",
            ),
            (
                "170141183460469231731687303715884105727",
                "170141183460469231731687303715884105727.0",
            ),
        ] {
            assert_eq!(d(lu).to_string(), ecrit, "{lu}");
        }
        for refuse in [
            "",
            ".",
            "-",
            "1e3",
            "INF",
            "1.2.3",
            "1 2",
            "é",
            "--1",
            // Trop de chiffres, après la virgule ou avant.
            "0.000000000000000000000000000000000000001",
            "170141183460469231731687303715884105728",
        ] {
            assert_eq!(Decimal::lire(refuse), None, "{refuse}");
        }
    }

    #[test]
    fn les_operations_sont_exactes_ou_absentes() {
        let ecrit = |r: Option<Decimal>| r.map(|r| r.to_string());
        let vaut = |texte: &str| Some(texte.to_string());
        assert_eq!(ecrit(d("0.1").plus(d("0.2"))), vaut("0.3"));
        assert_eq!(ecrit(d("1.5").plus(d("-1.5"))), vaut("0.0"));
        assert_eq!(ecrit(d("1.1").fois(d("1.1"))), vaut("1.21"));
        assert_eq!(ecrit(d("1").divise_par(d("8"))), vaut("0.125"));
        assert_eq!(ecrit(d("0.3").divise_par(d("0.1"))), vaut("3.0"));
        assert_eq!(ecrit(d("-7.5").divise_par(d("-2.5"))), vaut("3.0"));
        assert_eq!(ecrit(d("0").divise_par(d("3"))), vaut("0.0"));
        assert_eq!(d("1").divise_par(d("3")), None);
        let grand = d("170141183460469231731687303715884105727");
        assert_eq!(grand.plus(d("1")), None);
        assert_eq!(grand.plus(d("0.1")), None);
        assert_eq!(grand.fois(d("2")), None);
        assert_eq!(Decimal::entier(i128::MIN).oppose(), None);
    }

    #[test]
    fn un_decimal_s_arrondit_comme_xpath_le_veut() {
        for (x, plancher, plafond, arrondi) in [
            ("2.5", "2.0", "3.0", "3.0"),
            ("-2.5", "-3.0", "-2.0", "-2.0"),
            ("2.4", "2.0", "3.0", "2.0"),
            ("-2.6", "-3.0", "-2.0", "-3.0"),
            ("7", "7.0", "7.0", "7.0"),
            (
                "0.99999999999999999999999999999999999999",
                "0.0",
                "1.0",
                "1.0",
            ),
        ] {
            let x = d(x);
            let rendus = [x.plancher(), x.plafond(), x.arrondi()].map(|y| y.to_string());
            assert_eq!(rendus, [plancher, plafond, arrondi], "{x}");
        }
        assert_eq!((d("-2.9").tronque(), d("2.9").tronque()), (-2, 2));
    }

    #[test]
    fn deux_decimaux_se_comparent_sans_deborder() {
        let croissants = [
            "-170141183460469231731687303715884105727",
            "-1.5",
            "-1.4",
            "-0.1",
            "0",
            "0.00000000000000000000000000000000000001",
            "0.1",
            "0.1000000000000000000000000000000000001",
            "1",
            "170141183460469231731687303715884105726",
            "170141183460469231731687303715884105727",
        ];
        for (i, a) in croissants.iter().enumerate() {
            for (j, b) in croissants.iter().enumerate() {
                assert_eq!(d(a).cmp(&d(b)), i.cmp(&j), "{a} {b}");
            }
        }
    }

    #[test]
    fn un_decimal_se_compare_a_la_valeur_exacte_d_un_double() {
        use Ordering::{Equal, Greater, Less};
        for (a, x, ordre) in [
            ("0.5", 0.5, Equal),
            // Le double le plus proche de 0,1 est un peu plus grand que lui.
            ("0.1", 0.1, Less),
            ("0.3", 0.3, Greater),
            ("-0.1", -0.1, Greater),
            ("0", -0.0, Equal),
            ("0", 5e-324, Less),
            ("0", -5e-324, Greater),
            ("-0.5", 0.5, Less),
            ("9007199254740993", 9_007_199_254_740_992.0, Greater),
            ("1", f64::INFINITY, Less),
            ("1", f64::NEG_INFINITY, Greater),
            ("170141183460469231731687303715884105727", 1e300, Less),
        ] {
            assert_eq!(d(a).comparer_au_double(x), Some(ordre), "{a} {x:e}");
        }
        assert_eq!(d("1").comparer_au_double(f64::NAN), None);
    }

    #[test]
    fn un_decimal_devient_le_double_le_plus_proche_et_en_revient() {
        for texte in [
            "0.1",
            "-12.75",
            "123456789012345678.5",
            "0.30000000000000004",
            "5",
        ] {
            assert_eq!(
                d(texte).en_double(),
                texte.parse::<f64>().unwrap(),
                "{texte}"
            );
        }
        for x in [0.1, 1.0 / 3.0, -2.5e10, 1e-30] {
            assert_eq!(Decimal::proche(x).unwrap().en_double(), x, "{x:e}");
        }
        assert!(Decimal::proche(1e-300).unwrap().est_nul());
        for x in [1e39, f64::INFINITY, f64::NAN] {
            assert_eq!(Decimal::proche(x), None, "{x:e}");
        }
    }
}
