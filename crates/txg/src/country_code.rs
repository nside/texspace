//! ISO 3166-1 alpha-2 country code lookup for localized and multilingual country names.
//!
//! Covers all 249 ISO 3166-1 alpha-2 territories (plus `XK` for Kosovo), mapping both standard
//! English names and OSM/Overture/WOF native endonyms (including multilingual slash-separated
//! labels such as `"België / Belgique / Belgien"` and `"Mauritius / Maurice"`).

/// Map a localized, bilingual, or English country name to its uppercase ISO 3166-1 alpha-2 code
/// (e.g. `"United States"` -> `"US"`, `"Deutschland"` -> `"DE"`, `"日本"` -> `"JP"`,
/// `"Mauritius / Maurice"` -> `"MU"`).
pub fn country_name_to_iso2(raw: &str) -> Option<&'static str> {
    let cleaned = clean_country_str(raw);
    if cleaned.is_empty() {
        return None;
    }
    if let Some(cc) = lookup_single(&cleaned) {
        return Some(cc);
    }
    // Some sources append an alpha-2/3 abbreviation to a full country label.
    // Never use a single word from an otherwise unrecognized multi-word name.
    let label = cleaned.strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
        .filter(|(_, suffix)| matches!(suffix.len(), 2 | 3) && suffix.bytes().all(|b| b.is_ascii_alphabetic()))
        .map_or(cleaned.as_str(), |(name, _)| name.trim());
    let mut code = None;
    for part in label.split(['/', '–', '—']).flat_map(|p| p.split(" - ")) {
        let part = part.trim();
        if let Some(cc) = lookup_single(part) {
            if code.is_some_and(|prev| prev != cc) {
                return None;
            }
            code = Some(cc);
        } else {
            // Unseparated bilingual labels such as "Djibouti جيبوتي"
            // are safe only when every token independently agrees.
            for token in part.split_whitespace() {
                let cc = lookup_single(token)?;
                if code.is_some_and(|prev| prev != cc) {
                    return None;
                }
                code = Some(cc);
            }
        }
    }
    code
}

/// Unambiguous ISO 3166-1 alpha-2 territory fallback when a shard stores an autonomous territory
/// in `region` or `locality` without a separate `LAYER_COUNTRY` polygon (e.g. Hong Kong, Macao,
/// Puerto Rico). Never matches region names that collide with sovereign states (e.g. Georgia).
pub fn territory_fallback_iso2(region: Option<&str>, locality: Option<&str>) -> Option<&'static str> {
    for cand in [region, locality].into_iter().flatten() {
        let low = clean_country_str(cand);
        match low.as_str() {
            "hong kong" | "hong kong sar" | "香港" | "香港特別行政區" => return Some("HK"),
            "macao" | "macau" | "macao sar" | "macau sar" | "澳門" | "澳门" => return Some("MO"),
            "puerto rico" => return Some("PR"),
            _ => {}
        }
    }
    None
}

fn clean_country_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        match ch {
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' => continue,
            '\u{2019}' | '\u{2018}' | '\u{02bb}' | '\u{02bc}' => out.push('\''),
            _ => {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn lookup_single(s: &str) -> Option<&'static str> {
    Some(match s {
        // A
        "andorra" => "AD",
        "united arab emirates" | "uae" | "الإمارات العربية المتحدة" | "الإمارات" => "AE",
        "afghanistan" | "افغانستان" => "AF",
        "antigua and barbuda" => "AG",
        "anguilla" => "AI",
        "albania" | "shqipëria" | "shqiperia" => "AL",
        "armenia" | "հայաստան" => "AM",
        "angola" => "AO",
        "antarctica" => "AQ",
        "argentina" => "AR",
        "american samoa" => "AS",
        "austria" | "österreich" | "osterreich" => "AT",
        "australia" => "AU",
        "aruba" => "AW",
        "åland" | "åland islands" | "aland" | "aland islands" => "AX",
        "azerbaijan" | "azərbaycan" | "azerbaycan" => "AZ",

        // B
        "bosnia and herzegovina" | "bosna i hercegovina" | "босна и херцеговина" => "BA",
        "barbados" => "BB",
        "bangladesh" | "বাংলাদেশ" => "BD",
        "belgium" | "belgië" | "belgie" | "belgique" | "belgien" => "BE",
        "burkina faso" => "BF",
        "bulgaria" | "българия" => "BG",
        "bahrain" | "البحرين" => "BH",
        "burundi" => "BI",
        "benin" | "bénin" => "BJ",
        "saint barthélemy" | "saint barthelemy" | "saint-barthélemy" => "BL",
        "bermuda" => "BM",
        "brunei" | "brunei darussalam" | "بروني" => "BN",
        "bolivia" | "estado plurinacional de bolivia" => "BO",
        "bonaire, sint eustatius and saba" | "caribbean netherlands" => "BQ",
        "brazil" | "brasil" => "BR",
        "bahamas" | "the bahamas" => "BS",
        "bhutan" | "འབྲུག་ཡུལ།" | "འབྲུག་ཡུལ" => "BT",
        "bouvet island" => "BV",
        "botswana" => "BW",
        "belarus" | "беларусь" => "BY",
        "belize" => "BZ",

        // C
        "canada" => "CA",
        "cocos (keeling) islands" | "cocos islands" => "CC",
        "democratic republic of the congo"
        | "democratic republic of congo"
        | "république démocratique du congo"
        | "republique democratique du congo"
        | "dr congo"
        | "congo-kinshasa" => "CD",
        "central african republic" | "république centrafricaine" | "ködörösêse tî bêafrîka" => "CF",
        "congo"
        | "republic of the congo"
        | "république du congo"
        | "congo-brazzaville" => "CG",
        "switzerland" | "schweiz" | "suisse" | "svizzera" | "svizra" => "CH",
        "côte d'ivoire" | "cote d'ivoire" | "ivory coast" => "CI",
        "cook islands" => "CK",
        "chile" => "CL",
        "cameroon" | "cameroun" => "CM",
        "china" | "people's republic of china" | "中国" | "中华人民共和国" | "中華人民共和國" => "CN",
        "colombia" => "CO",
        "costa rica" => "CR",
        "cuba" => "CU",
        "cape verde" | "cabo verde" => "CV",
        "curaçao" | "curacao" => "CW",
        "christmas island" => "CX",
        "cyprus" | "κύπρος" | "kıbrıs" | "kibris" => "CY",
        "czechia" | "czech republic" | "česko" | "cesko" | "česká republika" => "CZ",

        // D
        "germany" | "deutschland" => "DE",
        "djibouti" | "جيبوتي" => "DJ",
        "denmark" | "danmark" => "DK",
        "dominica" => "DM",
        "dominican republic" | "república dominicana" | "republica dominicana" => "DO",
        "algeria" | "algérie" | "algerie" | "الجزائر" | "ⵍⵣⵣⴰⵢⴻⵔ" | "ⵍⵣⵣⴰⵢⴻⵔ الجزائر" => "DZ",

        // E
        "ecuador" => "EC",
        "estonia" | "eesti" => "EE",
        "egypt" | "مصر" => "EG",
        "western sahara" | "الصحراء الغربية" => "EH",
        "eritrea" | "ኤርትራ" | "إرتريا" => "ER",
        "spain" | "españa" | "espana" => "ES",
        "ethiopia" | "ኢትዮጵያ" => "ET",

        // F
        "finland" | "suomi" => "FI",
        "fiji" | "viti" => "FJ",
        "falkland islands" | "islas malvinas" => "FK",
        "micronesia" | "federated states of micronesia" => "FM",
        "faroe islands" | "føroyar" | "foroyar" => "FO",
        "france" | "république française" => "FR",

        // G
        "gabon" => "GA",
        "united kingdom" | "great britain" | "uk" => "GB",
        "grenada" => "GD",
        "georgia" | "საქართველო" => "GE",
        "french guiana" | "guyane" => "GF",
        "guernsey" => "GG",
        "ghana" => "GH",
        "gibraltar" => "GI",
        "greenland" | "kalaallit nunaat" => "GL",
        "gambia" | "the gambia" => "GM",
        "guinea" | "guinée" | "guinee" => "GN",
        "guadeloupe" => "GP",
        "equatorial guinea" | "guinea ecuatorial" | "guinée équatoriale" => "GQ",
        "greece" | "ελλάς" | "ελλάδα" | "hellas" => "GR",
        "south georgia and the south sandwich islands" | "south georgia & south sandwich islands" => "GS",
        "guatemala" => "GT",
        "guam" => "GU",
        "guinea-bissau" | "guiné-bissau" | "guine-bissau" => "GW",
        "guyana" => "GY",

        // H
        "hong kong" | "hong kong sar" | "香港" => "HK",
        "heard island and mcdonald islands" => "HM",
        "honduras" => "HN",
        "croatia" | "hrvatska" => "HR",
        "haiti" | "ayiti" | "haïti" => "HT",
        "hungary" | "magyarország" | "magyarorszag" => "HU",

        // I
        "indonesia" => "ID",
        "ireland" | "éire" | "eire" | "republic of ireland" => "IE",
        "israel" | "ישראל" | "إسرائيل" => "IL",
        "isle of man" | "ellan vannin" => "IM",
        "india" | "भारत" => "IN",
        "british indian ocean territory" => "IO",
        "iraq" | "العراق" => "IQ",
        "iran" | "ایران" => "IR",
        "iceland" | "ísland" | "island" => "IS",
        "italy" | "italia" => "IT",

        // J
        "jersey" => "JE",
        "jamaica" => "JM",
        "jordan" | "الأردن" => "JO",
        "japan" | "日本" | "にほん" | "にっぽん" => "JP",

        // K
        "kenya" => "KE",
        "kyrgyzstan" | "кыргызстан" => "KG",
        "cambodia" | "ព្រះរាជាណាចក្រកម្ពុជា" | "កម្ពុជា" => "KH",
        "kiribati" => "KI",
        "comoros" | "komori" | "جزر القمر" | "comores" => "KM",
        "saint kitts and nevis" => "KN",
        "north korea" | "조선민주주의인민공화국" | "democratic people's republic of korea" => "KP",
        "south korea" | "republic of korea" | "korea" | "대한민국" | "한국" => "KR",
        "kuwait" | "الكويت" => "KW",
        "cayman islands" => "KY",
        "kazakhstan" | "қазақстан" | "казахстан" => "KZ",

        // L
        "laos" | "lao people's democratic republic" | "ປະເທດລາວ" | "ສປປ ລາວ" => "LA",
        "lebanon" | "لبنان" => "LB",
        "saint lucia" => "LC",
        "liechtenstein" => "LI",
        "sri lanka" | "ශ්රී ලංකාව" | "இலங்கை" => "LK",
        "liberia" => "LR",
        "lesotho" => "LS",
        "lithuania" | "lietuva" => "LT",
        "luxembourg" | "lëtzebuerg" | "letzebuerg" | "luxemburg" => "LU",
        "latvia" | "latvija" => "LV",
        "libya" | "ليبيا" | "ⵍⵉⴱⵢⴰ" => "LY",

        // M
        "morocco" | "maroc" | "المغرب" | "ⵍⵎⵖⵔⵉⴱ" => "MA",
        "monaco" => "MC",
        "moldova" | "republic of moldova" | "republica moldova" => "MD",
        "montenegro" | "crna gora" | "црна гора" => "ME",
        "saint martin" | "saint-martin" => "MF",
        "madagascar" | "madagasikara" => "MG",
        "marshall islands" | "m̧ajeļ" => "MH",
        "north macedonia" | "северна македонија" | "macedonia" => "MK",
        "mali" => "ML",
        "myanmar" | "burma" | "မြန်မာ" => "MM",
        "mongolia" | "монгол улс" | "монгол" | "монгол улс ᠮᠤᠩᠭᠤᠯ ᠤᠯᠤᠰ" | "ᠮᠤᠩᠭᠤᠯ" => "MN",
        "macao" | "macau" | "macao sar" | "澳門" | "澳门" => "MO",
        "northern mariana islands" => "MP",
        "martinique" => "MQ",
        "mauritania" | "mauritanie" | "موريتانيا" => "MR",
        "montserrat" => "MS",
        "malta" => "MT",
        "mauritius" | "maurice" | "moris" => "MU",
        "maldives" | "ދިވެހިރާއްޖެ" => "MV",
        "malawi" => "MW",
        "mexico" | "méxico" => "MX",
        "malaysia" => "MY",
        "mozambique" | "moçambique" | "mocambique" => "MZ",

        // N
        "namibia" => "NA",
        "new caledonia" | "nouvelle-calédonie" => "NC",
        "niger" => "NE",
        "norfolk island" => "NF",
        "nigeria" => "NG",
        "nicaragua" => "NI",
        "netherlands" | "the netherlands" | "nederland" | "holland" => "NL",
        "norway" | "norge" | "noreg" => "NO",
        "nepal" | "नेपाल" => "NP",
        "nauru" => "NR",
        "niue" => "NU",
        "new zealand" | "aotearoa" => "NZ",

        // O
        "oman" | "عمان" | "عُمان" => "OM",

        // P
        "panama" | "panamá" => "PA",
        "peru" | "perú" => "PE",
        "french polynesia" | "polynésie française" => "PF",
        "papua new guinea" | "papua niugini" => "PG",
        "philippines" | "pilipinas" => "PH",
        "pakistan" | "پاکستان" => "PK",
        "poland" | "polska" => "PL",
        "saint pierre and miquelon" | "saint-pierre-et-miquelon" => "PM",
        "pitcairn" | "pitcairn islands" => "PN",
        "puerto rico" => "PR",
        "palestine" | "state of palestine" | "فلسطين" | "palestinian territories" => "PS",
        "portugal" => "PT",
        "palau" | "belau" => "PW",
        "paraguay" | "paraguái" | "paraguai" => "PY",

        // Q
        "qatar" | "قطر" => "QA",

        // R
        "réunion" | "reunion" | "la réunion" => "RE",
        "romania" | "românia" => "RO",
        "serbia" | "србија" | "srbija" => "RS",
        "russia" | "russian federation" | "россия" | "российская федерация" => "RU",
        "rwanda" => "RW",

        // S
        "saudi arabia" | "السعودية" | "المملكة العربية السعودية" => "SA",
        "solomon islands" => "SB",
        "seychelles" | "sesel" => "SC",
        "sudan" | "السودان" => "SD",
        "sweden" | "sverige" => "SE",
        "singapore" | "singapura" | "新加坡" => "SG",
        "saint helena" | "saint helena, ascension and tristan da cunha" => "SH",
        "slovenia" | "slovenija" => "SI",
        "svalbard and jan mayen" => "SJ",
        "slovakia" | "slovensko" | "slovak republic" => "SK",
        "sierra leone" => "SL",
        "san marino" => "SM",
        "senegal" | "sénégal" => "SN",
        "somalia" | "soomaaliya" | "الصومال" => "SO",
        "suriname" => "SR",
        "south sudan" => "SS",
        "são tomé and príncipe" | "sao tome and principe" | "são tomé e príncipe" => "ST",
        "el salvador" => "SV",
        "sint maarten" => "SX",
        "syria" | "syrian arab republic" | "سوريا" | "سورية" => "SY",
        "eswatini" | "swaziland" => "SZ",

        // T
        "turks and caicos islands" => "TC",
        "chad" | "tchad" | "تشاد" => "TD",
        "french southern territories" => "TF",
        "togo" => "TG",
        "thailand" | "ประเทศไทย" => "TH",
        "tajikistan" | "тоҷикистон" | "таджикистан" => "TJ",
        "tokelau" => "TK",
        "timor-leste" | "east timor" => "TL",
        "turkmenistan" | "türkmenistan" => "TM",
        "tunisia" | "tunisie" | "تونس" => "TN",
        "tonga" => "TO",
        "turkey" | "türkiye" | "turkiye" => "TR",
        "trinidad and tobago" => "TT",
        "tuvalu" => "TV",
        "taiwan" | "臺灣" | "台灣" | "中華民國" => "TW",
        "tanzania" | "united republic of tanzania" => "TZ",

        // U
        "ukraine" | "україна" => "UA",
        "uganda" => "UG",
        "united states minor outlying islands" => "UM",
        "united states" | "united states of america" | "usa" | "us" => "US",
        "uruguay" => "UY",
        "uzbekistan" | "o'zbekiston" | "ozbekiston" | "узбекистан" => "UZ",

        // V
        "vatican city"
        | "holy see"
        | "civitas vaticana"
        | "città del vaticano"
        | "citta del vaticano" => "VA",
        "saint vincent and the grenadines" => "VC",
        "venezuela" => "VE",
        "british virgin islands" => "VG",
        "u.s. virgin islands" | "united states virgin islands" => "VI",
        "vietnam" | "việt nam" | "viet nam" => "VN",
        "vanuatu" => "VU",

        // W / X / Y / Z
        "wallis and futuna" | "wallis-et-futuna" => "WF",
        "samoa" | "sāmoa" => "WS",
        "kosovo" | "kosova" | "косово" => "XK",
        "yemen" | "اليمن" => "YE",
        "mayotte" => "YT",
        "south africa" | "suid-afrika" => "ZA",
        "zambia" => "ZM",
        "zimbabwe" => "ZW",

        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_issue_1_and_planet_endonyms_to_iso2() {
        let cases = [
            ("United States", "US"),
            ("Deutschland", "DE"),
            ("日本", "JP"),
            ("Mauritius / Maurice", "MU"),
            ("België / Belgique / Belgien", "BE"),
            ("Schweiz / Suisse / Svizzera / Svizra", "CH"),
            ("Civitas Vaticana - Città del Vaticano", "VA"),
            ("Κύπρος - Kıbrıs", "CY"),
            ("Maroc ⵍⵎⵖⵔⵉⴱ المغرب", "MA"),
            ("ⵍⵣⵣⴰⵢⴻⵔ الجزائر", "DZ"),
            ("ⵍⵉⴱⵢⴰ ليبيا Libya", "LY"),
            ("Монгол улс ᠮᠤᠩᠭᠤᠯ ᠤᠯᠤᠰ", "MN"),
            ("ኤርትራ Eritrea إرتريا", "ER"),
            ("ព្រះរាជាណាចក្រ\u{200b}កម្ពុជា", "KH"),
            ("འབྲུག་ཡུལ།", "BT"),
            ("Oʻzbekiston", "UZ"),
            ("Côte d’Ivoire", "CI"),
            ("Éire / Ireland", "IE"),
            ("Suomi / Finland", "FI"),
            ("Kosova / Kosovo", "XK"),
            ("대한민국", "KR"),
            ("臺灣", "TW"),
            ("中国", "CN"),
            ("ประเทศไทย", "TH"),
            ("Việt Nam", "VN"),
            ("Uruguay", "UY"),
            ("United Kingdom", "GB"),
            ("France", "FR"),
            ("Canada", "CA"),
        ];
        for (name, expected) in cases {
            assert_eq!(
                country_name_to_iso2(name),
                Some(expected),
                "expected {expected} for {name:?}"
            );
        }
    }

    #[test]
    fn whole_names_and_consistent_translations_only() {
        for (label, expected) in [
            ("Papua New Guinea (PNG)", "PG"),
            ("Christmas Island (AU)", "CX"),
            ("South Georgia & South Sandwich Islands", "GS"),
            ("South Sudan (SS)", "SS"),
            ("Democratic Republic of Congo", "CD"),
            ("ශ්‍රී ලංකාව", "LK"),
            ("Djibouti جيبوتي", "DJ"),
        ] {
            assert_eq!(country_name_to_iso2(label), Some(expected));
        }
        for label in ["Canada / France", "Unknown Island", "New Jersey"] {
            assert_eq!(country_name_to_iso2(label), None);
        }
    }

    #[test]
    fn territory_fallback_handles_hk_mo_pr_without_false_positives() {
        assert_eq!(territory_fallback_iso2(Some("Puerto Rico"), Some("San Juan")), Some("PR"));
        assert_eq!(territory_fallback_iso2(Some("灣仔區 Wan Chai District"), Some("Hong Kong")), Some("HK"));
        assert_eq!(territory_fallback_iso2(Some("Macao SAR"), None), Some("MO"));
        assert_eq!(territory_fallback_iso2(Some("Georgia"), Some("Atlanta")), None);
        assert_eq!(territory_fallback_iso2(Some("New Jersey"), Some("Newark")), None);
    }
}
