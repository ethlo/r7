//! What the name a filter or predicate is given names, and whether anything can have that name:
//! one that nothing can have is refused, since a filter would silently do nothing for it, and a
//! predicate under `not` would always hold.

use r7_config::validation::{Validation, is_blank, shown_to};

/// Reports a `name` that no header or cookie can have. A missing or blank one is left to the
/// settings' own check, where they have one.
pub(crate) fn check(component: &str, name: Option<&str>, v: &mut Validation) {
    let Some(name) = name else { return };
    match component {
        "RemoveRequestHeader"
        | "RemoveResponseHeader"
        | "RequireRequestHeader"
        | "RequireMatchRequestHeader"
        | "HasRequestHeader"
        | "HasResponseHeader"
        | "MatchRequestHeader"
        | "MatchResponseHeader"
        | "RequestHeader"
        | "ResponseHeader" => {
            if !v.has_errors() {
                v.http_token("name", Some(name));
            }
        }
        "SetRequestCookie"
        | "RemoveRequestCookie"
        | "RequireCookie"
        | "RequireMatchCookie"
        | "Cookie"
        | "HasCookie"
        | "MatchCookie" => {
            if !v.has_errors() {
                cookie(name, v);
            }
        }
        "AddRequestHeader" | "SetRequestHeader" | "AddResponseHeader" | "SetResponseHeader" => {
            not_framing("name", name, v);
        }
        _ => {}
    }
}

/// A cookie's name as r7 reads it: up to the first `=` of a part between `;`, trimmed. More
/// than RFC 6265 allows, such as `prefs[lang]`, is sent by real clients.
fn cookie(name: &str, v: &mut Validation) {
    let wrong = name.chars().position(|c| matches!(c, ';' | '=') || c.is_control());
    if is_blank(name) {
        v.field_error("name", "'name' cannot be blank");
    } else if wrong.is_some() || name.starts_with(' ') || name.ends_with(' ') {
        v.invalid_text(
            "name",
            Some(&wrong.map_or_else(|| name.to_owned(), |index| shown_to(name, index))),
            "no cookie can have this name: it cannot hold ';', '=' or a control character, or start or end with a space",
        );
    } else {
        v.safe_header_text("name", Some(name));
    }
}

/// Refuses the headers that say where a message ends: r7 writes them for the body it sends, and
/// another length would run one message into the next.
pub(crate) fn not_framing(field: &str, name: &str, v: &mut Validation) {
    if ["Content-Length", "Transfer-Encoding"]
        .iter()
        .any(|h| h.eq_ignore_ascii_case(name))
    {
        v.invalid_text(
            field,
            Some(name),
            "cannot be set: r7 writes this header for the body it sends, and a wrong one breaks the connection",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cookie_name_is_shown_up_to_what_is_wrong_with_it() {
        for (name, shown) in [("session=pw", "'session=\u{2026}'"), ("a=", "'a='"), (" a", "' a'")] {
            let mut problems = Vec::new();
            check("HasCookie", Some(name), &mut Validation::new(&mut problems));
            assert!(problems[0].message.ends_with(&format!("got {shown}")), "{problems:?}");
        }
    }

    #[test]
    fn names_that_clients_send_are_taken() {
        for (component, name) in [
            ("RequireCookie", "prefs[lang]"),
            ("RemoveRequestCookie", "$Version"),
            ("HasCookie", "a b"),
            ("RemoveRequestHeader", "x_a.b"),
            ("RemoveResponseHeader", "Content-Length"),
            ("SetRequestHeader", "Content-Length-Seen"),
            ("RequireQueryParameter", "a b="),
        ] {
            let mut problems = Vec::new();
            check(component, Some(name), &mut Validation::new(&mut problems));
            assert!(problems.is_empty(), "{component} {name}");
        }
    }
}
