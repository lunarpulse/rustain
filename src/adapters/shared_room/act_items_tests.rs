use super::act_items::{NewItem, check_new_item, product_notice};
use super::{MAX_PRODUCT_BYTES, RoomRefusal};

fn item(domain: &str, title: &str) -> NewItem {
    NewItem {
        domain: domain.to_owned(),
        title: title.to_owned(),
    }
}

#[test]
fn a_title_of_100_bytes_is_taken_and_one_more_is_not() {
    assert_eq!(check_new_item(&item("docs", &"t".repeat(100))), Ok(()));
    assert_eq!(
        check_new_item(&item("docs", &"t".repeat(101))),
        Err(RoomRefusal::TitleTooLong)
    );
    // Bytes, not characters: 34 three-byte characters are 102 bytes.
    assert_eq!(
        check_new_item(&item("docs", &"\u{20ac}".repeat(34))),
        Err(RoomRefusal::TitleTooLong)
    );
}

#[test]
fn an_item_needs_a_domain_and_a_title_of_one_plain_line() {
    let long = "d".repeat(41);
    for (domain, title) in [
        ("", "title"),
        ("docs", ""),
        ("docs", "   "),
        ("docs", "two\nlines"),
        ("do\ncs", "title"),
        ("docs", "bidi \u{202e} text"),
        (long.as_str(), "title"),
    ] {
        assert_eq!(
            check_new_item(&item(domain, title)),
            Err(RoomRefusal::ItemTextInvalid),
            "{domain:?} / {title:?}"
        );
    }
    assert_eq!(check_new_item(&item(&"d".repeat(40), "title")), Ok(()));
}

#[test]
fn the_producers_notice_names_the_size_and_the_limit_in_whole_megabytes() {
    let mb = 1024 * 1024;
    assert_eq!(
        product_notice(18 * mb),
        "Not posted: the body is 18 MB and the room takes up to 16 MB."
    );
    assert_eq!(
        product_notice(MAX_PRODUCT_BYTES + 1),
        "Not posted: the body is 17 MB and the room takes up to 16 MB."
    );
}
