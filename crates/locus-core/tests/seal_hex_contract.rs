//! Behavior contract for the shared hex-shape predicates in `locus_core::seal`.
//!
//! Grant ids, session ids, nonces and token secrets are validated with these
//! before they become file names or are compared, so the contract is about
//! what a hostile or mistyped value can never get through as.

use locus_core::seal::{is_hex, is_hex_of_len, is_lower_hex_of_len, random_hex};

#[test]
fn minted_values_always_satisfy_the_strictest_shape() {
    for bytes in [8, 16, 32] {
        let v = random_hex(bytes);
        assert!(is_lower_hex_of_len(&v, bytes * 2), "{v}");
        assert!(is_hex_of_len(&v, bytes * 2), "{v}");
        assert!(is_hex(&v), "{v}");
    }
}

#[test]
fn hex_accepts_either_case_but_nothing_else() {
    assert!(is_hex("deadBEEF0123"));
    for bad in [
        "",
        "xyz",
        "dead beef",
        "dead\n",
        "0x12",
        "../ab",
        "ab/cd",
        "ab\0",
        "é1",
    ] {
        assert!(!is_hex(bad), "{bad:?}");
    }
}

#[test]
fn exact_length_is_enforced_in_both_directions() {
    assert!(is_hex_of_len("abcd", 4));
    assert!(!is_hex_of_len("abc", 4));
    assert!(!is_hex_of_len("abcde", 4));
    assert!(!is_hex_of_len("abcg", 4));
    assert!(is_lower_hex_of_len("abcd", 4));
    assert!(!is_lower_hex_of_len("abc", 4));
    assert!(!is_lower_hex_of_len("abcde", 4));
}

#[test]
fn lowercase_shape_rejects_uppercase_so_on_disk_names_stay_canonical() {
    assert!(is_hex_of_len("ABCD", 4));
    assert!(!is_lower_hex_of_len("ABCD", 4));
    assert!(!is_lower_hex_of_len("abcD", 4));
    assert!(!is_lower_hex_of_len("abc-", 4));
}

#[test]
fn width_is_counted_in_bytes_so_multibyte_text_cannot_pad_a_short_id() {
    // Two 2-byte characters are length 4 but not hex.
    assert!(!is_hex_of_len("éé", 4));
    assert!(!is_lower_hex_of_len("éé", 4));
}

#[test]
fn an_empty_value_is_never_hex() {
    assert!(!is_hex(""));
    assert!(!is_hex_of_len("", 0));
    assert!(!is_lower_hex_of_len("", 4));
}
