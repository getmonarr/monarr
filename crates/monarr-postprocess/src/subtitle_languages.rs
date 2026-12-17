//! Offline subtitle labels. Data from the Library of Congress ISO 639-1/2
//! table (English name, bibliographic and terminologic codes), extended with
//! common ISO 639-3 tags and legacy aliases from the IANA language registry.
//! https://www.loc.gov/standards/iso639-2/ISO-639-2_utf-8.txt
//! https://www.iana.org/assignments/language-subtag-registry/language-subtag-registry
//! Reserved, uncoded, multiple and undetermined values are not named languages.
use serde_json::{json, Value};
use std::{collections::HashMap, sync::LazyLock};

type Language = (&'static str, &'static str, &'static [&'static str]);

static BY_CODE: LazyLock<HashMap<&'static str, &'static Language>> = LazyLock::new(|| {
    let mut index = HashMap::new();
    for entry in LANGUAGES {
        index.insert(entry.0, entry);
        for alias in entry.2 {
            index.insert(*alias, entry);
        }
    }
    index
});

/// The named languages available for display, independent of download policy.
/// Each alias is a code that resolves to the same canonical language.
pub fn subtitle_language_catalog() -> Value {
    Value::Array(
        LANGUAGES
            .iter()
            .map(|(code, name, aliases)| json!({"code":code,"name":name,"aliases":aliases}))
            .collect(),
    )
}

/// Resolve language, script and regional tags without assigning a name to an
/// unknown code or to a subtitle flag.
pub fn subtitle_language_name(raw: &str) -> Option<&'static str> {
    let code = normalize_tag(raw)?;
    BY_CODE.get(code.as_str()).map(|entry| entry.1)
}

/// Keep unlisted three-letter primary subtags for detected tracks. They do
/// not expand the selectable catalog. Never infer a language from SDH or CC.
pub(crate) fn normalize_tag(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.len() > 255 {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let mut parts = lower.split(['-', '_']).peekable();
    let mut primary = parts.next()?;
    if !matches!(primary.len(), 2 | 3)
        || !primary.bytes().all(|b| b.is_ascii_lowercase())
        || matches!(primary, "cc" | "sdh" | "unk")
    {
        return None;
    }
    if let Some(entry) = BY_CODE.get(primary) {
        primary = entry.0;
    } else if primary.len() != 3 {
        return None;
    }

    // Some Chinese tags still use an extended language subtag, e.g.
    // zh-yue-HK. Keep those distinct from generic zh-Hant or zh-HK.
    if primary == "zh" {
        if let Some(&extended) = parts.peek() {
            if matches!(
                extended,
                "cmn"
                    | "yue"
                    | "nan"
                    | "wuu"
                    | "hak"
                    | "gan"
                    | "hsn"
                    | "cdo"
                    | "cjy"
                    | "cpx"
                    | "czh"
            ) {
                primary = extended;
                parts.next();
            }
        }
    }
    // Validate the suffix before collapsing a BCP-47 tag. A filename flag
    // or padded garbage must never become a positive language match.
    let mut extension = false;
    let mut private = false;
    let mut needs_value = false;
    for part in parts {
        if part.is_empty() || part.len() > 8 || !part.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        if part.len() == 1 && !private {
            if needs_value {
                return None;
            }
            extension = true;
            private = part == "x";
            needs_value = true;
        } else {
            if !extension
                && part.len() < 4
                && !(part.bytes().all(|b| b.is_ascii_alphabetic())
                    || (part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit())))
            {
                return None;
            }
            needs_value = false;
        }
    }
    (!needs_value).then(|| primary.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{normalize_lang_code, parse_sidecar_filename};

    #[test]
    fn catalog_codes_and_aliases_are_unambiguous_and_round_trip() {
        let catalog = subtitle_language_catalog();
        let rows = catalog.as_array().unwrap();
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            let canonical = row["code"].as_str().unwrap();
            let name = row["name"].as_str().unwrap();
            assert!(!name.is_empty());
            for entry in std::iter::once(&row["code"]).chain(row["aliases"].as_array().unwrap()) {
                let tag = entry.as_str().unwrap();
                assert!(seen.insert(tag), "duplicate tag: {tag}");
                assert_eq!(normalize_lang_code(tag), canonical);
                assert_eq!(subtitle_language_name(tag), Some(name));
            }
        }
        assert!(
            rows.iter()
                .filter(|row| row["code"].as_str().unwrap().len() == 2)
                .count()
                >= 183
        );
        for raw in [
            "und", "mis", "mul", "zxx", "SDH", "CC", "unk", "zz", "en--US", "en-", "en-x",
        ] {
            assert_eq!(subtitle_language_name(raw), None, "{raw}");
        }
    }

    #[test]
    fn aliases_regions_and_specific_chinese_languages() {
        for (tag, canonical) in [
            (" ENG ", "en"),
            ("es-419", "es"),
            ("FRE", "fr"),
            ("fra", "fr"),
            ("rus", "ru"),
            ("pt_BR", "pt"),
            ("sr-Latn-RS", "sr"),
            ("zh-Hant-TW", "zh"),
            ("fil-PH", "fil"),
            ("alb", "sq"),
            ("sqi", "sq"),
            ("per", "fa"),
            ("fas", "fa"),
            ("iw", "he"),
            ("nob", "nb"),
            ("nno", "nn"),
            ("zh-yue-HK", "yue"),
            ("zh_cmn_Hans_CN", "cmn"),
        ] {
            assert_eq!(normalize_lang_code(tag), canonical);
        }
        assert_eq!(subtitle_language_name("YUE-HK"), Some("Cantonese"));
        assert_eq!(subtitle_language_name("cmn"), Some("Mandarin Chinese"));
        assert_eq!(normalize_lang_code("aaa"), "aaa");
        assert_eq!(subtitle_language_name("aaa"), None);
    }

    #[test]
    fn sidecars_disambiguate_hindi_and_hearing_impaired_flags() {
        for (suffix, lang, impaired) in [
            ("hi", Some("hi"), false),
            ("hin", Some("hi"), false),
            ("hi-IN.sdh", Some("hi"), true),
            ("en.HI", Some("en"), true),
            ("hi.es", Some("es"), true),
            ("pt_BR.cc", Some("pt"), true),
            ("CC", None, true),
            ("SDH", None, true),
            ("mul", None, false),
            ("und", None, false),
            ("zxx", None, false),
            ("mis", None, false),
        ] {
            let parsed = parse_sidecar_filename("Movie", &format!("Movie.{suffix}.srt")).unwrap();
            assert_eq!(parsed.language.as_deref(), lang, "{suffix}");
            assert_eq!(parsed.hearing_impaired, impaired, "{suffix}");
        }
        for bad in ["es.fr", "en--US", "en-", "en.", "en/it", "English"] {
            assert!(parse_sidecar_filename("Movie", &format!("Movie.{bad}.srt")).is_none());
        }
    }
}

// Canonical code, display label, alternative codes. Sorted by English name.
#[rustfmt::skip]
const LANGUAGES: &[Language] = &[
    ("ab", "Abkhazian", &["abk"]),
    ("ace", "Achinese", &[]),
    ("ach", "Acoli", &[]),
    ("ada", "Adangme", &[]),
    ("ady", "Adyghe", &[]),
    ("aa", "Afar", &["aar"]),
    ("afh", "Afrihili", &[]),
    ("af", "Afrikaans", &["afr"]),
    ("afa", "Afro-Asiatic languages", &[]),
    ("ain", "Ainu", &[]),
    ("ak", "Akan", &["aka"]),
    ("akk", "Akkadian", &[]),
    ("sq", "Albanian", &["alb", "sqi"]),
    ("ale", "Aleut", &[]),
    ("alg", "Algonquian languages", &[]),
    ("tut", "Altaic languages", &[]),
    ("ase", "American Sign Language", &[]),
    ("am", "Amharic", &["amh"]),
    ("anp", "Angika", &[]),
    ("apa", "Apache languages", &[]),
    ("ar", "Arabic", &["ara"]),
    ("an", "Aragonese", &["arg"]),
    ("arp", "Arapaho", &[]),
    ("arw", "Arawak", &[]),
    ("hy", "Armenian", &["arm", "hye"]),
    ("rup", "Aromanian", &[]),
    ("art", "Artificial languages", &[]),
    ("as", "Assamese", &["asm"]),
    ("ast", "Asturian", &[]),
    ("ath", "Athapascan languages", &[]),
    ("aus", "Australian languages", &[]),
    ("map", "Austronesian languages", &[]),
    ("av", "Avaric", &["ava"]),
    ("ae", "Avestan", &["ave"]),
    ("awa", "Awadhi", &[]),
    ("ay", "Aymara", &["aym"]),
    ("az", "Azerbaijani", &["aze"]),
    ("ban", "Balinese", &[]),
    ("bat", "Baltic languages", &[]),
    ("bal", "Baluchi", &[]),
    ("bm", "Bambara", &["bam"]),
    ("bai", "Bamileke languages", &[]),
    ("bad", "Banda languages", &[]),
    ("bjn", "Banjar", &[]),
    ("bnt", "Bantu languages", &[]),
    ("bas", "Basa", &[]),
    ("ba", "Bashkir", &["bak"]),
    ("eu", "Basque", &["baq", "eus"]),
    ("btk", "Batak languages", &[]),
    ("bej", "Beja", &[]),
    ("be", "Belarusian", &["bel"]),
    ("bem", "Bemba", &[]),
    ("bn", "Bengali", &["ben"]),
    ("ber", "Berber languages", &[]),
    ("bho", "Bhojpuri", &[]),
    ("bih", "Bihari languages", &["bh"]),
    ("bik", "Bikol", &[]),
    ("bin", "Bini", &[]),
    ("bi", "Bislama", &["bis"]),
    ("byn", "Blin", &[]),
    ("zbl", "Blissymbols", &[]),
    ("bs", "Bosnian", &["bos"]),
    ("bra", "Braj", &[]),
    ("br", "Breton", &["bre"]),
    ("bfi", "British Sign Language", &[]),
    ("bug", "Buginese", &[]),
    ("bg", "Bulgarian", &["bul"]),
    ("bua", "Buriat", &[]),
    ("my", "Burmese", &["bur", "mya"]),
    ("cad", "Caddo", &[]),
    ("yue", "Cantonese", &[]),
    ("hns", "Caribbean Hindustani", &[]),
    ("ca", "Catalan", &["cat"]),
    ("cau", "Caucasian languages", &[]),
    ("ceb", "Cebuano", &[]),
    ("cel", "Celtic languages", &[]),
    ("cai", "Central American Indian languages", &[]),
    ("km", "Central Khmer", &["khm"]),
    ("ckb", "Central Kurdish", &[]),
    ("chg", "Chagatai", &[]),
    ("cmc", "Chamic languages", &[]),
    ("ch", "Chamorro", &["cha"]),
    ("ce", "Chechen", &["che"]),
    ("chr", "Cherokee", &[]),
    ("chy", "Cheyenne", &[]),
    ("hne", "Chhattisgarhi", &[]),
    ("chb", "Chibcha", &[]),
    ("ny", "Chichewa", &["nya"]),
    ("zh", "Chinese", &["chi", "zho"]),
    ("chn", "Chinook jargon", &[]),
    ("chp", "Chipewyan", &[]),
    ("cho", "Choctaw", &[]),
    ("cu", "Church Slavic", &["chu"]),
    ("chk", "Chuukese", &[]),
    ("cv", "Chuvash", &["chv"]),
    ("nwc", "Classical Newari", &[]),
    ("syc", "Classical Syriac", &[]),
    ("cop", "Coptic", &[]),
    ("kw", "Cornish", &["cor"]),
    ("co", "Corsican", &["cos"]),
    ("cr", "Cree", &["cre"]),
    ("mus", "Creek", &[]),
    ("crp", "Creoles and pidgins", &[]),
    ("cpe", "Creoles and pidgins, English based", &[]),
    ("cpf", "Creoles and pidgins, French-based", &[]),
    ("cpp", "Creoles and pidgins, Portuguese-based", &[]),
    ("crh", "Crimean Tatar", &[]),
    ("hr", "Croatian", &["hrv"]),
    ("cus", "Cushitic languages", &[]),
    ("cs", "Czech", &["cze", "ces"]),
    ("dak", "Dakota", &[]),
    ("da", "Danish", &["dan"]),
    ("dar", "Dargwa", &[]),
    ("prs", "Dari", &[]),
    ("del", "Delaware", &[]),
    ("din", "Dinka", &[]),
    ("dv", "Divehi", &["div"]),
    ("doi", "Dogri", &[]),
    ("dra", "Dravidian languages", &[]),
    ("dua", "Duala", &[]),
    ("nl", "Dutch", &["dut", "nld"]),
    ("dse", "Dutch Sign Language", &[]),
    ("dum", "Dutch, Middle (ca.1050-1350)", &[]),
    ("dyu", "Dyula", &[]),
    ("dz", "Dzongkha", &["dzo"]),
    ("frs", "Eastern Frisian", &[]),
    ("efi", "Efik", &[]),
    ("egy", "Egyptian (Ancient)", &[]),
    ("arz", "Egyptian Arabic", &[]),
    ("eka", "Ekajuk", &[]),
    ("elx", "Elamite", &[]),
    ("en", "English", &["eng"]),
    ("enm", "English, Middle (1100-1500)", &[]),
    ("ang", "English, Old (ca.450-1100)", &[]),
    ("myv", "Erzya", &[]),
    ("eo", "Esperanto", &["epo"]),
    ("et", "Estonian", &["est"]),
    ("ee", "Ewe", &["ewe"]),
    ("ewo", "Ewondo", &[]),
    ("fan", "Fang", &[]),
    ("fat", "Fanti", &[]),
    ("fo", "Faroese", &["fao"]),
    ("fj", "Fijian", &["fij"]),
    ("fil", "Filipino", &[]),
    ("fi", "Finnish", &["fin"]),
    ("fiu", "Finno-Ugrian languages", &[]),
    ("fon", "Fon", &[]),
    ("fr", "French", &["fre", "fra"]),
    ("fsl", "French Sign Language", &[]),
    ("frm", "French, Middle (ca.1400-1600)", &[]),
    ("fro", "French, Old (842-ca.1400)", &[]),
    ("fur", "Friulian", &[]),
    ("ff", "Fulah", &["ful"]),
    ("gaa", "Ga", &[]),
    ("car", "Galibi Carib", &[]),
    ("gl", "Galician", &["glg"]),
    ("gan", "Gan Chinese", &[]),
    ("lg", "Ganda", &["lug"]),
    ("gay", "Gayo", &[]),
    ("gba", "Gbaya", &[]),
    ("gez", "Geez", &[]),
    ("ka", "Georgian", &["geo", "kat"]),
    ("de", "German", &["ger", "deu"]),
    ("gmh", "German, Middle High (ca.1050-1500)", &[]),
    ("goh", "German, Old High (ca.750-1050)", &[]),
    ("gem", "Germanic languages", &[]),
    ("gil", "Gilbertese", &[]),
    ("gon", "Gondi", &[]),
    ("gor", "Gorontalo", &[]),
    ("got", "Gothic", &[]),
    ("grb", "Grebo", &[]),
    ("grc", "Greek, Ancient (to 1453)", &[]),
    ("gn", "Guarani", &["grn"]),
    ("gu", "Gujarati", &["guj"]),
    ("afb", "Gulf Arabic", &[]),
    ("gwi", "Gwich'in", &[]),
    ("hai", "Haida", &[]),
    ("ht", "Haitian Creole", &["hat"]),
    ("cnh", "Hakha Chin", &[]),
    ("hak", "Hakka Chinese", &[]),
    ("bgc", "Haryanvi", &[]),
    ("mey", "Hassaniyya", &[]),
    ("ha", "Hausa", &["hau"]),
    ("haw", "Hawaiian", &[]),
    ("he", "Hebrew", &["heb", "iw"]),
    ("hz", "Herero", &["her"]),
    ("hil", "Hiligaynon", &[]),
    ("him", "Himachali languages", &[]),
    ("hi", "Hindi", &["hin"]),
    ("ho", "Hiri Motu", &["hmo"]),
    ("hit", "Hittite", &[]),
    ("hmn", "Hmong", &[]),
    ("czh", "Huizhou Chinese", &[]),
    ("hu", "Hungarian", &["hun"]),
    ("hup", "Hupa", &[]),
    ("iba", "Iban", &[]),
    ("is", "Icelandic", &["ice", "isl"]),
    ("io", "Ido", &["ido"]),
    ("ig", "Igbo", &["ibo"]),
    ("ijo", "Ijo languages", &[]),
    ("ilo", "Iloko", &[]),
    ("smn", "Inari Sami", &[]),
    ("inc", "Indic languages", &[]),
    ("ine", "Indo-European languages", &[]),
    ("id", "Indonesian", &["ind", "in"]),
    ("inh", "Ingush", &[]),
    ("ia", "Interlingua (International Auxiliary Language Association)", &["ina"]),
    ("ie", "Interlingue", &["ile"]),
    ("iu", "Inuktitut", &["iku"]),
    ("ik", "Inupiaq", &["ipk"]),
    ("ira", "Iranian languages", &[]),
    ("pes", "Iranian Persian", &[]),
    ("ga", "Irish", &["gle"]),
    ("isg", "Irish Sign Language", &[]),
    ("mga", "Irish, Middle (900-1200)", &[]),
    ("sga", "Irish, Old (to 900)", &[]),
    ("iro", "Iroquoian languages", &[]),
    ("it", "Italian", &["ita"]),
    ("ja", "Japanese", &["jpn"]),
    ("jsl", "Japanese Sign Language", &[]),
    ("jv", "Javanese", &["jav", "jw"]),
    ("cjy", "Jinyu Chinese", &[]),
    ("jrb", "Judeo-Arabic", &[]),
    ("jpr", "Judeo-Persian", &[]),
    ("kbd", "Kabardian", &[]),
    ("kab", "Kabyle", &[]),
    ("kac", "Kachin", &[]),
    ("kl", "Kalaallisut", &["kal"]),
    ("xal", "Kalmyk", &[]),
    ("kam", "Kamba", &[]),
    ("kn", "Kannada", &["kan"]),
    ("kr", "Kanuri", &["kau"]),
    ("kaa", "Kara-Kalpak", &[]),
    ("krc", "Karachay-Balkar", &[]),
    ("krl", "Karelian", &[]),
    ("kar", "Karen languages", &[]),
    ("ks", "Kashmiri", &["kas"]),
    ("csb", "Kashubian", &[]),
    ("kaw", "Kawi", &[]),
    ("kk", "Kazakh", &["kaz"]),
    ("kha", "Khasi", &[]),
    ("khi", "Khoisan languages", &[]),
    ("kho", "Khotanese", &[]),
    ("ki", "Kikuyu", &["kik"]),
    ("kmb", "Kimbundu", &[]),
    ("rw", "Kinyarwanda", &["kin"]),
    ("tlh", "Klingon", &[]),
    ("kv", "Komi", &["kom"]),
    ("kg", "Kongo", &["kon"]),
    ("kok", "Konkani", &[]),
    ("ko", "Korean", &["kor"]),
    ("kos", "Kosraean", &[]),
    ("kpe", "Kpelle", &[]),
    ("kro", "Kru languages", &[]),
    ("kj", "Kuanyama", &["kua"]),
    ("kum", "Kumyk", &[]),
    ("ku", "Kurdish", &["kur"]),
    ("kru", "Kurukh", &[]),
    ("kut", "Kutenai", &[]),
    ("ky", "Kyrgyz", &["kir"]),
    ("lad", "Ladino", &[]),
    ("lah", "Lahnda", &[]),
    ("lam", "Lamba", &[]),
    ("day", "Land Dayak languages", &[]),
    ("lo", "Lao", &["lao"]),
    ("la", "Latin", &["lat"]),
    ("lv", "Latvian", &["lav"]),
    ("apc", "Levantine Arabic", &[]),
    ("lez", "Lezghian", &[]),
    ("li", "Limburgan", &["lim"]),
    ("ln", "Lingala", &["lin"]),
    ("lt", "Lithuanian", &["lit"]),
    ("jbo", "Lojban", &[]),
    ("nds", "Low German", &[]),
    ("dsb", "Lower Sorbian", &[]),
    ("loz", "Lozi", &[]),
    ("lu", "Luba-Katanga", &["lub"]),
    ("lua", "Luba-Lulua", &[]),
    ("lui", "Luiseno", &[]),
    ("smj", "Lule Sami", &[]),
    ("lun", "Lunda", &[]),
    ("luo", "Luo (Kenya and Tanzania)", &[]),
    ("lus", "Lushai", &[]),
    ("lb", "Luxembourgish", &["ltz"]),
    ("mk", "Macedonian", &["mac", "mkd"]),
    ("mad", "Madurese", &[]),
    ("mag", "Magahi", &[]),
    ("mai", "Maithili", &[]),
    ("mak", "Makasar", &[]),
    ("mg", "Malagasy", &["mlg"]),
    ("ms", "Malay", &["may", "msa"]),
    ("ml", "Malayalam", &["mal"]),
    ("mt", "Maltese", &["mlt"]),
    ("mnc", "Manchu", &[]),
    ("mdr", "Mandar", &[]),
    ("cmn", "Mandarin Chinese", &[]),
    ("man", "Mandingo", &[]),
    ("mni", "Manipuri", &[]),
    ("mno", "Manobo languages", &[]),
    ("gv", "Manx", &["glv"]),
    ("mi", "Maori", &["mao", "mri"]),
    ("arn", "Mapudungun", &[]),
    ("mr", "Marathi", &["mar"]),
    ("chm", "Mari", &[]),
    ("mh", "Marshallese", &["mah"]),
    ("mwr", "Marwari", &[]),
    ("mas", "Masai", &[]),
    ("myn", "Mayan languages", &[]),
    ("men", "Mende", &[]),
    ("acm", "Mesopotamian Arabic", &[]),
    ("mic", "Mi'kmaq", &[]),
    ("cdo", "Min Dong Chinese", &[]),
    ("nan", "Min Nan Chinese", &[]),
    ("min", "Minangkabau", &[]),
    ("mwl", "Mirandese", &[]),
    ("el", "Modern Greek (1453-)", &["gre", "ell"]),
    ("moh", "Mohawk", &[]),
    ("mdf", "Moksha", &[]),
    ("mkh", "Mon-Khmer languages", &[]),
    ("lol", "Mongo", &[]),
    ("mn", "Mongolian", &["mon"]),
    ("cnr", "Montenegrin", &[]),
    ("ary", "Moroccan Arabic", &[]),
    ("mos", "Mossi", &[]),
    ("mun", "Munda languages", &[]),
    ("nqo", "N'Ko", &[]),
    ("nah", "Nahuatl languages", &[]),
    ("ars", "Najdi Arabic", &[]),
    ("na", "Nauru", &["nau"]),
    ("nv", "Navajo", &["nav"]),
    ("ng", "Ndonga", &["ndo"]),
    ("nap", "Neapolitan", &[]),
    ("new", "Nepal Bhasa", &[]),
    ("ne", "Nepali", &["nep"]),
    ("nia", "Nias", &[]),
    ("nic", "Niger-Kordofanian languages", &[]),
    ("ssa", "Nilo-Saharan languages", &[]),
    ("niu", "Niuean", &[]),
    ("nog", "Nogai", &[]),
    ("non", "Norse, Old", &[]),
    ("nai", "North American Indian languages", &[]),
    ("nd", "North Ndebele", &["nde"]),
    ("tts", "Northeastern Thai", &[]),
    ("frr", "Northern Frisian", &[]),
    ("kmr", "Northern Kurdish", &[]),
    ("se", "Northern Sami", &["sme"]),
    ("uzn", "Northern Uzbek", &[]),
    ("no", "Norwegian", &["nor"]),
    ("nb", "Norwegian Bokmål", &["nob"]),
    ("nn", "Norwegian Nynorsk", &["nno"]),
    ("nub", "Nubian languages", &[]),
    ("nym", "Nyamwezi", &[]),
    ("nyn", "Nyankole", &[]),
    ("nyo", "Nyoro", &[]),
    ("nzi", "Nzima", &[]),
    ("oc", "Occitan (post 1500)", &["oci"]),
    ("arc", "Official Aramaic (700-300 BCE)", &[]),
    ("oj", "Ojibwa", &["oji"]),
    ("or", "Oriya", &["ori"]),
    ("om", "Oromo", &["orm"]),
    ("osa", "Osage", &[]),
    ("os", "Ossetian", &["oss"]),
    ("oto", "Otomian languages", &[]),
    ("pal", "Pahlavi", &[]),
    ("pau", "Palauan", &[]),
    ("pi", "Pali", &["pli"]),
    ("pam", "Pampanga", &[]),
    ("pag", "Pangasinan", &[]),
    ("pap", "Papiamento", &[]),
    ("paa", "Papuan languages", &[]),
    ("ps", "Pashto", &["pus"]),
    ("nso", "Pedi", &[]),
    ("fa", "Persian", &["per", "fas"]),
    ("peo", "Persian, Old (ca.600-400 B.C.)", &[]),
    ("phi", "Philippine languages", &[]),
    ("phn", "Phoenician", &[]),
    ("pon", "Pohnpeian", &[]),
    ("pl", "Polish", &["pol"]),
    ("pt", "Portuguese", &["por"]),
    ("pra", "Prakrit languages", &[]),
    ("pro", "Provençal, Old (to 1500)", &[]),
    ("cpx", "Pu-Xian Chinese", &[]),
    ("pa", "Punjabi", &["pan"]),
    ("qu", "Quechua", &["que"]),
    ("raj", "Rajasthani", &[]),
    ("rap", "Rapanui", &[]),
    ("rar", "Rarotongan", &[]),
    ("roa", "Romance languages", &[]),
    ("ro", "Romanian", &["rum", "ron", "mo"]),
    ("rm", "Romansh", &["roh"]),
    ("rom", "Romany", &[]),
    ("rn", "Rundi", &["run"]),
    ("ru", "Russian", &["rus"]),
    ("sal", "Salishan languages", &[]),
    ("sam", "Samaritan Aramaic", &[]),
    ("smi", "Sami languages", &[]),
    ("sm", "Samoan", &["smo"]),
    ("sgs", "Samogitian", &[]),
    ("sad", "Sandawe", &[]),
    ("sg", "Sango", &["sag"]),
    ("sa", "Sanskrit", &["san"]),
    ("sat", "Santali", &[]),
    ("sc", "Sardinian", &["srd"]),
    ("sas", "Sasak", &[]),
    ("sco", "Scots", &[]),
    ("gd", "Scottish Gaelic", &["gla"]),
    ("sel", "Selkup", &[]),
    ("sem", "Semitic languages", &[]),
    ("sr", "Serbian", &["srp"]),
    ("sh", "Serbo-Croatian", &[]),
    ("srr", "Serer", &[]),
    ("shn", "Shan", &[]),
    ("sn", "Shona", &["sna"]),
    ("ii", "Sichuan Yi", &["iii"]),
    ("scn", "Sicilian", &[]),
    ("sid", "Sidamo", &[]),
    ("sgn", "Sign Languages", &[]),
    ("bla", "Siksika", &[]),
    ("sd", "Sindhi", &["snd"]),
    ("si", "Sinhala", &["sin"]),
    ("sit", "Sino-Tibetan languages", &[]),
    ("sio", "Siouan languages", &[]),
    ("sms", "Skolt Sami", &[]),
    ("den", "Slave (Athapascan)", &[]),
    ("sla", "Slavic languages", &[]),
    ("sk", "Slovak", &["slo", "slk"]),
    ("sl", "Slovenian", &["slv"]),
    ("sog", "Sogdian", &[]),
    ("so", "Somali", &["som"]),
    ("son", "Songhai languages", &[]),
    ("snk", "Soninke", &[]),
    ("wen", "Sorbian languages", &[]),
    ("sai", "South American Indian languages", &[]),
    ("azb", "South Azerbaijani", &[]),
    ("nr", "South Ndebele", &["nbl"]),
    ("alt", "Southern Altai", &[]),
    ("sma", "Southern Sami", &[]),
    ("st", "Southern Sotho", &["sot"]),
    ("es", "Spanish", &["spa"]),
    ("srn", "Sranan Tongo", &[]),
    ("arb", "Standard Arabic", &[]),
    ("zgh", "Standard Moroccan Tamazight", &[]),
    ("suk", "Sukuma", &[]),
    ("sux", "Sumerian", &[]),
    ("su", "Sundanese", &["sun"]),
    ("sus", "Susu", &[]),
    ("sw", "Swahili", &["swa"]),
    ("ss", "Swati", &["ssw"]),
    ("sv", "Swedish", &["swe"]),
    ("gsw", "Swiss German", &[]),
    ("syr", "Syriac", &[]),
    ("tl", "Tagalog", &["tgl"]),
    ("ty", "Tahitian", &["tah"]),
    ("tai", "Tai languages", &[]),
    ("tg", "Tajik", &["tgk"]),
    ("tmh", "Tamashek", &[]),
    ("ta", "Tamil", &["tam"]),
    ("tt", "Tatar", &["tat"]),
    ("te", "Telugu", &["tel"]),
    ("ter", "Tereno", &[]),
    ("tet", "Tetum", &[]),
    ("th", "Thai", &["tha"]),
    ("bo", "Tibetan", &["tib", "bod"]),
    ("tig", "Tigre", &[]),
    ("ti", "Tigrinya", &["tir"]),
    ("tem", "Timne", &[]),
    ("tiv", "Tiv", &[]),
    ("dgr", "Tlicho", &[]),
    ("tli", "Tlingit", &[]),
    ("tpi", "Tok Pisin", &[]),
    ("tkl", "Tokelau", &[]),
    ("tog", "Tonga (Nyasa)", &[]),
    ("to", "Tonga (Tonga Islands)", &["ton"]),
    ("tsi", "Tsimshian", &[]),
    ("ts", "Tsonga", &["tso"]),
    ("tn", "Tswana", &["tsn"]),
    ("tum", "Tumbuka", &[]),
    ("aeb", "Tunisian Arabic", &[]),
    ("tup", "Tupi languages", &[]),
    ("tr", "Turkish", &["tur"]),
    ("ota", "Turkish, Ottoman (1500-1928)", &[]),
    ("tk", "Turkmen", &["tuk"]),
    ("tvl", "Tuvalu", &[]),
    ("tyv", "Tuvinian", &[]),
    ("tw", "Twi", &["twi"]),
    ("udm", "Udmurt", &[]),
    ("uga", "Ugaritic", &[]),
    ("uk", "Ukrainian", &["ukr"]),
    ("umb", "Umbundu", &[]),
    ("hsb", "Upper Sorbian", &[]),
    ("ur", "Urdu", &["urd"]),
    ("ug", "Uyghur", &["uig"]),
    ("uz", "Uzbek", &["uzb"]),
    ("vai", "Vai", &[]),
    ("ve", "Venda", &["ven"]),
    ("vi", "Vietnamese", &["vie"]),
    ("vo", "Volapük", &["vol"]),
    ("vot", "Votic", &[]),
    ("wak", "Wakashan languages", &[]),
    ("wa", "Walloon", &["wln"]),
    ("war", "Waray", &[]),
    ("was", "Washo", &[]),
    ("cy", "Welsh", &["wel", "cym"]),
    ("fy", "Western Frisian", &["fry"]),
    ("pnb", "Western Panjabi", &[]),
    ("wal", "Wolaitta", &[]),
    ("wo", "Wolof", &["wol"]),
    ("wuu", "Wu Chinese", &[]),
    ("xh", "Xhosa", &["xho"]),
    ("hsn", "Xiang Chinese", &[]),
    ("sah", "Yakut", &[]),
    ("yao", "Yao", &[]),
    ("yap", "Yapese", &[]),
    ("yi", "Yiddish", &["yid", "ji"]),
    ("yo", "Yoruba", &["yor"]),
    ("ypk", "Yupik languages", &[]),
    ("znd", "Zande languages", &[]),
    ("zap", "Zapotec", &[]),
    ("zza", "Zaza", &[]),
    ("zen", "Zenaga", &[]),
    ("za", "Zhuang", &["zha"]),
    ("zu", "Zulu", &["zul"]),
    ("zun", "Zuni", &[]),
];
