pub mod normalize;
pub mod phonetic;
pub mod trigram;

pub use normalize::{
    canonicalize_token, enumerate_subsequences, fuzzy_canonicalize_ordinal,
    fuzzy_canonicalize_suffix_subseq, is_bare_street_affix, is_eligible_for_fuzzy,
    is_junk_attribute, is_numeric_like, is_stopword, normalize_attribute, normalize_housenumber,
    strip_directional_affix, strip_street_suffix, tokenize, Subsequence,
};
pub use phonetic::{double_metaphone, phonetic_match, phrase_phonetic_match};
pub use trigram::{
    decode_roaring, encode_roaring, extract_trigrams, score_fuzzy_similarity, TrigramIndexBuilder,
};
