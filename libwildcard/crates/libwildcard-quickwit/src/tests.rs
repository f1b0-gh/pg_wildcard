use super::*;
use libwildcard_core::{Matcher, View};

#[test]
fn raw_query_declines_ambiguous_or_unbounded_syntax() {
    assert!(raw_candidate("*timeout*").is_some());
    for p in ["", "a?b", "ab\\*", "☃", "x:y", "abc\0"] {
        assert!(raw_candidate(p).is_none());
    }
    assert!(raw_candidate(&"a".repeat(8193)).is_none());
}

#[test]
fn raw_index_keys_cover_exact_wildcard_matches() {
    let words: [&[u8]; 11] = [
        b"",
        b"ab",
        b"net-*",
        b"net-host",
        b"normal timeout",
        b"xabcdef",
        b"0123456789012",
        "☃-net".as_bytes(),
        b"question?",
        b"n\0et",
        b"x\xffabc",
    ];
    let mut inputs: Vec<&[u8]> = words.to_vec();
    let overflow = "x".repeat(256);
    inputs.push(overflow.as_bytes());
    let freqs = BTreeMap::from([("74696d".into(), 10), ("696d65".into(), 1)]);
    for pattern in [
        "*",
        "net-*",
        r"net-\*",
        "*time*",
        "?*",
        r"question\?",
        "abc??",
        "*abcdef",
        "*x*abc*",
        "☃*",
        "*\0*",
        "01234567890*",
        r"abc\",
    ] {
        let matcher = Matcher::wildcard(pattern, View::Raw).unwrap();
        let query = gram_candidate(pattern.as_bytes(), &freqs).unwrap();
        for original in &inputs {
            if !matcher.is_match(original) {
                continue;
            }
            if let Some(keys) = index_keys(original) {
                if let Some(term) = query.pointer("/bool/should/0/term/keys") {
                    assert!(
                        keys.contains(term.as_str().unwrap()),
                        "{pattern:?} {original:?}"
                    );
                } else {
                    assert_eq!(query, json!({"match_all":{}}));
                }
            } else if query.get("match_all").is_none() {
                assert_eq!(
                    query.pointer("/bool/should/1/term/overflow"),
                    Some(&json!("true"))
                );
            }
        }
    }
    assert!(
        gram_candidate(
            &vec![b'a'; libwildcard_core::pattern::MAX_PATTERN_BYTES + 1],
            &freqs
        )
        .is_err()
    );
    assert_eq!(
        index_keys(b"abc").unwrap(),
        BTreeSet::from(["616263".into(), "p616263".into()])
    );
    assert!(index_keys(&[b'x'; 256]).is_none());
    assert!(index_keys(&[b'x'; 255]).is_some());
}

#[test]
fn prefix_and_rarest_literal_use_the_publication_vocabulary() {
    let freq = BTreeMap::from([("74696d".into(), 90), ("696d65".into(), 7)]);
    assert_eq!(
        gram_candidate(b"*time*", &freq).unwrap()["bool"]["should"][0],
        json!({"term":{"keys":"696d65"}})
    );
    assert_eq!(
        gram_candidate(b"time*", &freq).unwrap()["bool"]["should"][0],
        json!({"term":{"keys":"p74696d65"}})
    );
}
