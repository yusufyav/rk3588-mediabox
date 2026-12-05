//! Language codes made comparable (`media/subtitles/languages.py`).
//!
//! Addons send ISO 639-2 (`tur`, `eng`, both `ger` and `deu`), ISO 639-1
//! (`tr`), OpenSubtitles' own (`pob`) and sometimes a name; embedded tracks
//! carry whatever the muxer wrote. Preference and matching work on one form:
//! the two-letter code where there is one.

const CANONICAL: &[(&str, &str)] = &[
    ("tur", "tr"),
    ("eng", "en"),
    ("ger", "de"),
    ("deu", "de"),
    ("fre", "fr"),
    ("fra", "fr"),
    ("spa", "es"),
    ("spn", "es"),
    ("ita", "it"),
    ("por", "pt"),
    ("pob", "pt-br"),
    ("pb", "pt-br"),
    ("ptb", "pt-br"),
    ("rus", "ru"),
    ("ara", "ar"),
    ("jpn", "ja"),
    ("kor", "ko"),
    ("chi", "zh"),
    ("zho", "zh"),
    ("zht", "zh"),
    ("zhe", "zh"),
    ("dut", "nl"),
    ("nld", "nl"),
    ("pol", "pl"),
    ("swe", "sv"),
    ("nor", "no"),
    ("nob", "no"),
    ("dan", "da"),
    ("fin", "fi"),
    ("gre", "el"),
    ("ell", "el"),
    ("heb", "he"),
    ("hun", "hu"),
    ("cze", "cs"),
    ("ces", "cs"),
    ("rum", "ro"),
    ("ron", "ro"),
    ("bul", "bg"),
    ("hrv", "hr"),
    ("scr", "hr"),
    ("srp", "sr"),
    ("scc", "sr"),
    ("ukr", "uk"),
    ("per", "fa"),
    ("fas", "fa"),
    ("hin", "hi"),
    ("ind", "id"),
    ("tha", "th"),
    ("vie", "vi"),
    ("may", "ms"),
    ("msa", "ms"),
    ("slv", "sl"),
    ("slo", "sk"),
    ("slk", "sk"),
    ("est", "et"),
    ("lav", "lv"),
    ("lit", "lt"),
    ("cat", "ca"),
    ("baq", "eu"),
    ("eus", "eu"),
    ("glg", "gl"),
    ("alb", "sq"),
    ("sqi", "sq"),
    ("mac", "mk"),
    ("mkd", "mk"),
    ("bos", "bs"),
    ("ice", "is"),
    ("isl", "is"),
    ("aze", "az"),
    ("geo", "ka"),
    ("kat", "ka"),
    ("arm", "hy"),
    ("hye", "hy"),
    ("ben", "bn"),
    ("tam", "ta"),
    ("tel", "te"),
    ("urd", "ur"),
    ("kur", "ku"),
    ("turkish", "tr"),
    ("english", "en"),
    ("german", "de"),
    ("french", "fr"),
    ("spanish", "es"),
    ("italian", "it"),
    ("portuguese", "pt"),
    ("russian", "ru"),
    ("arabic", "ar"),
    ("türkçe", "tr"),
    // OpenSubtitles.com's own regional codes.
    ("pt-pt", "pt"),
    ("zh-cn", "zh"),
    ("zh-tw", "zh"),
];

/// `tur` -> `tr`, `pt-BR` -> `pt-br`, `und`/empty -> `None`.
pub fn canonical(code: Option<&str>) -> Option<String> {
    let code = code.filter(|code| !code.is_empty())?;
    let value = crate::py::strip(code).to_lowercase().replace('_', "-");
    if value.is_empty() || matches!(value.as_str(), "und" | "unk" | "mul" | "zxx" | "mis") {
        return None;
    }
    if let Some((_, canonical)) = CANONICAL.iter().find(|(from, _)| *from == value) {
        return Some((*canonical).to_string());
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::canonical;

    #[test]
    fn codes_become_one_form() {
        assert_eq!(canonical(Some("tur")).as_deref(), Some("tr"));
        assert_eq!(canonical(Some("TUR")).as_deref(), Some("tr"));
        assert_eq!(canonical(Some(" tr ")).as_deref(), Some("tr"));
        assert_eq!(canonical(Some("pt_BR")).as_deref(), Some("pt-br"));
        assert_eq!(canonical(Some("pob")).as_deref(), Some("pt-br"));
        assert_eq!(canonical(Some("Türkçe")).as_deref(), Some("tr"));
        assert_eq!(canonical(Some("zh-TW")).as_deref(), Some("zh"));
        assert_eq!(canonical(Some("klingon")).as_deref(), Some("klingon"));
        for none in [
            None,
            Some(""),
            Some("  "),
            Some("und"),
            Some("MUL"),
            Some("zxx"),
        ] {
            assert_eq!(canonical(none), None, "{none:?}");
        }
    }
}
