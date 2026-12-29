//! Text tokenization for full-text search.

/// A tokenizer splits text into searchable terms.
pub trait Tokenizer: Send + Sync {
    /// Tokenizes text into a list of normalized terms.
    fn tokenize(&self, text: &str) -> Vec<String>;

    /// Shows each term of `text`, in the order of the text, with the place of its word: for who
    /// looks for some of them, and keeps none.
    fn visit(&self, text: &str, see: &mut dyn FnMut(usize, &str)) {
        for (place, term) in self.tokenize(text).iter().enumerate() {
            see(place, term);
        }
    }

    /// ── L'IDENTITÉ DU TOKENIZER, POUR QUE L'INDEX DISE QUI L'A FAIT ────────
    ///
    /// Un index inverti n'est valide que pour le tokenizer qui l'a produit : les
    /// termes stockés SONT sa sortie. Changer de tokenizer (les mots vides, la
    /// longueur minimale, un stemmer, une langue) sans le dire rendrait un index
    /// périmé **silencieusement** — la recherche répondrait avec un vocabulaire
    /// que le code ne croit plus, et personne ne verrait d'erreur.
    ///
    /// Défaut par défaut dans tous les sens du terme : l'implémentation fournie
    /// rend le nom du type, donc toute implémentation est identifiée SANS rien
    /// écrire. Une implémentation qui porte des paramètres (une longueur
    /// minimale, une langue, une liste de mots vides) DOIT la surcharger : deux
    /// réglages différents sont deux tokenizers différents, et un index
    /// persistant doit le savoir.
    fn identite(&self) -> String {
        std::any::type_name::<Self>().to_string()
    }
}

/// The tokenizer of an index that is not given one.
///
/// A word is a run of letters and digits, in lower case and without its accents: `évaluer` is
/// found by `evaluer`. A name written in one piece is also cut where its case changes, since it is
/// looked for both ways: `getNodeProperty` gives `getnodeproperty`, `get`, `node`, `property`.
///
/// No word is left out. A list of common words is that of one language, and `this` or `on` are
/// also names; BM25 already gives next to nothing to a word that every document has.
///
/// # Example
///
/// ```
/// # #[cfg(feature = "text-index")]
/// # {
/// use obrain_core::index::text::{Tokenizer, WordTokenizer};
///
/// let words = WordTokenizer.tokenize("L'été, readFile");
/// assert_eq!(words, ["l", "ete", "readfile", "read", "file"]);
/// # }
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct WordTokenizer;

/// A longer run (a key, an encoded file) is nothing that anybody types.
const LONGEST_WORD: usize = 128;

/// The letters that `c` is written with once in lower case and without its accent, those of the
/// Latin alphabets of Europe. Empty: `c` is an accent by itself, as macOS writes them.
fn without_accent(c: char, to: &mut String) {
    let plain = match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' => "a",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        'æ' => "ae",
        'œ' => "oe",
        'ß' => "ss",
        '\u{300}'..='\u{36f}' => "",
        _ => return to.push(c),
    };
    to.push_str(plain);
}

/// Writes `run` in `word`, in lower case and without its accents.
fn plain<'w>(run: &str, word: &'w mut String) -> &'w str {
    word.clear();
    if run.is_ascii() {
        word.push_str(run);
        word.make_ascii_lowercase();
    } else {
        for c in run.chars().flat_map(char::to_lowercase) {
            without_accent(c, word);
        }
    }
    word
}

/// Whether `c` belongs to a word. An accent by itself does: it is on the letter before it.
fn of_a_word(c: char) -> bool {
    c.is_alphanumeric() || ('\u{300}'..='\u{36f}').contains(&c)
}

/// Shows the words of `run`, a run of letters and digits: itself, then its parts if its case changes.
/// `word` is where they are written, one after another.
fn words_of_a_run(run: &str, word: &mut String, mut see: impl FnMut(&str)) {
    if run.len() > LONGEST_WORD || plain(run, word).is_empty() {
        return;
    }
    see(word);
    // Most words are written in one case, or with a capital.
    if run.is_ascii() && !run.bytes().skip(1).any(|b| b.is_ascii_uppercase()) {
        return;
    }
    let mut start = 0;
    let mut before: Option<char> = None;
    let mut chars = run.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        // `readFile` before the F, `HTTPServer` before the S.
        let begins = c.is_uppercase()
            && before.is_some_and(|b| {
                b.is_lowercase()
                    || b.is_numeric()
                    || (b.is_uppercase() && chars.peek().is_some_and(|(_, n)| n.is_lowercase()))
            });
        if begins {
            see(plain(&run[start..at], word));
            start = at;
        }
        before = Some(c);
    }
    if start > 0 {
        see(plain(&run[start..], word));
    }
}

/// The runs of letters and digits of `text`.
pub(super) fn runs(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c| !of_a_word(c)).filter(|run| !run.is_empty())
}

impl Tokenizer for WordTokenizer {
    fn tokenize(&self, text: &str) -> Vec<String> {
        let mut words = Vec::new();
        self.visit(text, &mut |_, word| words.push(word.to_string()));
        words
    }

    fn visit(&self, text: &str, see: &mut dyn FnMut(usize, &str)) {
        let mut word = String::new();
        for (place, run) in runs(text).enumerate() {
            words_of_a_run(run, &mut word, |term| see(place, term));
        }
    }

    fn identite(&self) -> String {
        "words(1)".to_string()
    }
}

/// A simple Unicode-aware tokenizer with stop word removal.
///
/// Splits on non-alphanumeric characters, lowercases, and filters
/// common English stop words.
///
/// # Example
///
/// ```
/// # #[cfg(feature = "text-index")]
/// # {
/// use obrain_core::index::text::SimpleTokenizer;
/// use obrain_core::index::text::Tokenizer;
///
/// let tokenizer = SimpleTokenizer::new();
/// let tokens = tokenizer.tokenize("The Quick Brown Fox");
/// assert_eq!(tokens, vec!["quick", "brown", "fox"]);
/// # }
/// ```
pub struct SimpleTokenizer {
    min_token_length: usize,
}

impl SimpleTokenizer {
    /// Creates a new tokenizer with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            min_token_length: 2,
        }
    }

    /// Creates a tokenizer with a custom minimum token length.
    #[must_use]
    /// L'identité de CE tokenizer : son type **et** son réglage.
    ///
    /// « Simple » ne suffit pas : `with_min_length(2)` et `with_min_length(4)`
    /// ne produisent pas les mêmes termes, donc pas le même index. Les confondre
    /// ferait charger un index que le code actuel ne sait plus lire.
    fn identite_parametree(&self) -> String {
        format!("simple(min_length={})", self.min_token_length)
    }

    /// Crée un tokenizer simple qui écarte les termes de moins de
    /// `min_token_length` octets (et les mots vides).
    pub fn with_min_length(min_token_length: usize) -> Self {
        Self { min_token_length }
    }

    fn is_stop_word(word: &str) -> bool {
        matches!(
            word,
            "a" | "an"
                | "and"
                | "are"
                | "as"
                | "at"
                | "be"
                | "been"
                | "but"
                | "by"
                | "can"
                | "do"
                | "for"
                | "from"
                | "had"
                | "has"
                | "have"
                | "he"
                | "her"
                | "his"
                | "how"
                | "i"
                | "if"
                | "in"
                | "into"
                | "is"
                | "it"
                | "its"
                | "just"
                | "me"
                | "my"
                | "no"
                | "nor"
                | "not"
                | "of"
                | "on"
                | "or"
                | "our"
                | "out"
                | "own"
                | "she"
                | "so"
                | "some"
                | "such"
                | "than"
                | "that"
                | "the"
                | "their"
                | "them"
                | "then"
                | "there"
                | "these"
                | "they"
                | "this"
                | "to"
                | "too"
                | "up"
                | "us"
                | "very"
                | "was"
                | "we"
                | "were"
                | "what"
                | "when"
                | "where"
                | "which"
                | "while"
                | "who"
                | "whom"
                | "why"
                | "will"
                | "with"
                | "would"
                | "you"
                | "your"
        )
    }
}

impl Default for SimpleTokenizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Tokenizer for SimpleTokenizer {
    fn tokenize(&self, text: &str) -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .filter(|s| s.len() >= self.min_token_length && !Self::is_stop_word(s))
            .collect()
    }

    /// Surcharge OBLIGATOIRE ici : ce tokenizer a un réglage, et deux réglages
    /// différents sont deux vocabulaires différents.
    fn identite(&self) -> String {
        self.identite_parametree()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_is_found_without_its_accents_nor_its_case() {
        let t = WordTokenizer;
        assert_eq!(t.tokenize("Évaluer L'ÉTÉ"), ["evaluer", "l", "ete"]);
        // As macOS writes it: the letter, then its accent.
        assert_eq!(t.tokenize("e\u{301}te\u{301}"), ["ete"]);
        assert_eq!(
            t.tokenize("œuvre Straße Łódź"),
            ["oeuvre", "strasse", "lodz"]
        );
        assert_eq!(t.tokenize("Привет 世界"), ["привет", "世界"]);
        assert_eq!(t.tokenize("\u{301} — … "), Vec::<String>::new());
    }

    #[test]
    fn a_name_is_found_whole_and_by_its_parts() {
        let t = WordTokenizer;
        let cut = |s: &str| t.tokenize(s).join(" ");
        assert_eq!(cut("getNodeProperty"), "getnodeproperty get node property");
        assert_eq!(cut("get_node-property"), "get node property");
        assert_eq!(cut("HTTPServer"), "httpserver http server");
        assert_eq!(cut("GitHub"), "github git hub");
        assert_eq!(cut("vec2Slice"), "vec2slice vec2 slice");
        assert_eq!(cut("README Rust SHA256 v2"), "readme rust sha256 v2");
        assert_eq!(cut("étatDuDépôt"), "etatdudepot etat du depot");
        assert_eq!(cut("this on 7"), "this on 7");
        assert_eq!(cut(&"a".repeat(129)), "");
    }

    #[test]
    fn test_basic_tokenization() {
        let t = SimpleTokenizer::new();
        assert_eq!(t.tokenize("Hello World"), vec!["hello", "world"]);
    }

    #[test]
    fn test_stop_word_removal() {
        let t = SimpleTokenizer::new();
        let tokens = t.tokenize("the quick brown fox");
        assert_eq!(tokens, vec!["quick", "brown", "fox"]);
    }

    #[test]
    fn test_punctuation_split() {
        let t = SimpleTokenizer::new();
        let tokens = t.tokenize("hello, world! how's it going?");
        assert_eq!(tokens, vec!["hello", "world", "going"]);
    }

    #[test]
    fn test_empty_string() {
        let t = SimpleTokenizer::new();
        assert!(t.tokenize("").is_empty(), "résultat attendu vide");
    }

    #[test]
    fn test_only_stop_words() {
        let t = SimpleTokenizer::new();
        assert!(
            t.tokenize("the a an is").is_empty(),
            "résultat attendu vide"
        );
    }

    #[test]
    fn test_unicode() {
        let t = SimpleTokenizer::new();
        let tokens = t.tokenize("café résumé naïve");
        assert_eq!(tokens, vec!["café", "résumé", "naïve"]);
    }

    #[test]
    fn test_min_length_filter() {
        let t = SimpleTokenizer::with_min_length(3);
        let tokens = t.tokenize("go run the big dog");
        assert_eq!(tokens, vec!["run", "big", "dog"]);
    }

    #[test]
    fn test_numbers() {
        let t = SimpleTokenizer::new();
        let tokens = t.tokenize("version 2.0 released in 2025");
        assert_eq!(tokens, vec!["version", "released", "2025"]);
    }

    #[test]
    fn test_mixed_case() {
        let t = SimpleTokenizer::new();
        let tokens = t.tokenize("ObrainDB is FAST");
        assert_eq!(tokens, vec!["obraindb", "fast"]);
    }
}
