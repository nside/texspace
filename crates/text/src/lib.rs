pub mod coords;
pub mod normalize;
pub mod phonetic;
pub mod romanize;
pub mod trigram;
pub mod unit;

pub use coords::{decode_full_plus_code, parse_direct_coordinate};
pub use normalize::{
    canonicalize_token, contains_cjk, decompound_street_variants, enumerate_subsequences,
    fuzzy_canonicalize_ordinal, fuzzy_canonicalize_suffix_subseq, is_bare_street_affix,
    is_cjk_char, is_eligible_for_fuzzy, is_international_postal_token, is_junk_attribute,
    is_numeric_like, is_stopword, normalize_attribute, normalize_housenumber,
    strip_directional_affix, strip_street_suffix, tokenize, Subsequence,
};
pub use phonetic::{double_metaphone, phonetic_match, phrase_phonetic_match};
pub use romanize::{has_non_latin_script, romanize_to_latin_variants};
pub use trigram::{
    decode_roaring, encode_roaring, extract_trigrams, score_fuzzy_similarity, TrigramIndexBuilder,
};
pub use unit::{canonicalize_structured_unit, extract_sub_premise, SubPremise};
