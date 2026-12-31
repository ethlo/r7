//! The replacement syntax of RewritePath and TemplateRedirect: `$1` for a numbered group, `{name}`
//! for a named one, `{query.NAME}` for a query parameter, `{host.NAME}` for a label of the host and
//! `\x` for the literal character x: the parts, and the refusals loading reports.

use fancy_regex::Regex;

const QUERY_PREFIX: &str = "{query.";
const HOST_PREFIX: &str = "{host.";

/// The groups a template can name: none for a filter with no source pattern.
pub struct Groups<'r> {
    pattern: Option<&'r Regex>,
}

impl<'r> Groups<'r> {
    pub fn of(pattern: &'r Regex) -> Self {
        Groups { pattern: Some(pattern) }
    }

    pub fn none() -> Self {
        Groups { pattern: None }
    }

    fn count(&self) -> usize {
        self.pattern.map_or(0, |p| p.captures_len().saturating_sub(1))
    }

    fn named(&self, name: &str) -> Option<usize> {
        self.pattern?
            .capture_names()
            .enumerate()
            .find_map(|(i, n)| (n == Some(name)).then_some(i))
    }
}

/// Where in the target a part lands, which decides how a value is encoded there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Path,
    QueryOrFragment,
}

/// One piece of a parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// Text written in the template.
    Literal(String, Component),
    /// A capture group, by number.
    Group(usize, Component),
    /// A query parameter of the request (`{query.NAME}`).
    Query(String, Component),
    /// The label of the request's host that a wildcard of the route's `Host` names (`{host.NAME}`).
    Host(String, Component),
    /// The unescaped `?` of a decoded template, where the query starts.
    QueryStart,
    /// An escaped character in the query of a decoded template: text, never structure.
    Data(char),
}

/// Braces sent as written are escaped.
fn append_literal(literal: &mut String, c: char, wire: bool) {
    match c {
        '{' if wire => literal.push_str("%7B"),
        '}' if wire => literal.push_str("%7D"),
        c => literal.push(c),
    }
}

fn component_after(c: char, current: Component) -> Component {
    if c == '?' || c == '#' {
        Component::QueryOrFragment
    } else {
        current
    }
}

/// The parts of `template`, or the message naming its mistake. `wire` is TemplateRedirect's form,
/// sent as written; RewritePath's is decoded, and its first unescaped `?` starts the query.
pub fn parse(template: &str, groups: &Groups, wire: bool) -> Result<Vec<Part>, String> {
    let chars: Vec<char> = template.chars().collect();
    let group_count = groups.count();
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut component = Component::Path;
    let mut in_query = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() && in_query {
            flush(&mut parts, &mut literal, component);
            parts.push(Part::Data(chars[i + 1]));
            i += 2;
        } else if c == '\\' && i + 1 < chars.len() {
            append_literal(&mut literal, chars[i + 1], wire);
            if wire {
                component = component_after(chars[i + 1], component);
            }
            i += 2;
        } else if c == '$' {
            if chars.get(i + 1) == Some(&'{') {
                return Err("Write a named group as {name}, not $${name}.".to_owned());
            }
            let Some(mut reference) = chars.get(i + 1).and_then(|d| d.to_digit(10)).map(|d| d as usize) else {
                return Err(format!(
                    "Illegal group reference in: {} (write \\$ for a literal $)",
                    in_message(template, wire)
                ));
            };
            if groups.pattern.is_none() || reference > group_count {
                return Err(format!("${reference} needs a source pattern with that many groups."));
            }
            i += 2;
            // As Matcher.appendReplacement: further digits only while the number is a group
            while let Some(d) = chars.get(i).and_then(|d| d.to_digit(10)) {
                let next = reference * 10 + d as usize;
                if next > group_count {
                    break;
                }
                reference = next;
                i += 1;
            }
            flush(&mut parts, &mut literal, component);
            parts.push(Part::Group(reference, component));
        } else if c == '{' {
            let Some(close) = chars[i..].iter().position(|c| *c == '}').map(|p| p + i) else {
                return Err(format!(
                    "Unterminated {{ in: {} (write \\{{ for a literal brace)",
                    in_message(template, wire)
                ));
            };
            let name: String = chars[i + 1..close].iter().collect();
            flush(&mut parts, &mut literal, component);
            let query = name
                .strip_prefix(&QUERY_PREFIX[1..])
                .filter(|parameter| !parameter.is_empty());
            let host = name.strip_prefix(&HOST_PREFIX[1..]).filter(|label| !label.is_empty());
            match query {
                Some(parameter) => parts.push(Part::Query(parameter.to_owned(), component)),
                None => match (groups.named(&name), host) {
                    (Some(group), _) => parts.push(Part::Group(group, component)),
                    // Whether the route's match gives it is checked with the route
                    (None, Some(label)) => parts.push(Part::Host(label.to_owned(), component)),
                    (None, None) => {
                        return Err(format!(
                            "{{{name}}} needs a source pattern with that named group (write \\{{ for a literal brace)."
                        ));
                    }
                },
            }
            i = close + 1;
        } else if !wire && c == '?' && !in_query {
            flush(&mut parts, &mut literal, component);
            parts.push(Part::QueryStart);
            component = Component::QueryOrFragment;
            in_query = true;
            i += 1;
        } else {
            append_literal(&mut literal, c, wire);
            if wire {
                component = component_after(c, component);
            }
            i += 1;
        }
    }
    parts.push(Part::Literal(literal, component));
    Ok(parts)
}

/// The names in the `{host.NAME}` of a template, each once.
pub fn host_names(parts: &[Part]) -> Vec<String> {
    let mut names = Vec::new();
    for part in parts {
        if let Part::Host(name, _) = part
            && !names.contains(name)
        {
            names.push(name.clone());
        }
    }
    names
}

/// `template` as it may be shown: the value of each query parameter as `******`, unless all of it
/// is one reference, such as `{id}` or `$1`. An escaped `?`, `&` or `=` is text, as in `parse`.
pub fn masked(template: &str) -> String {
    const MASK: &str = "******";
    let mut shown = String::new();
    let mut rest = template;
    // The path, up to the ? that starts the query
    loop {
        let Some(token) = next_token(rest) else {
            return shown;
        };
        shown.push_str(token);
        rest = &rest[token.len()..];
        if token == "?" {
            break;
        }
    }
    let (mut name, mut value) = (String::new(), None::<Vec<&str>>);
    loop {
        let token = next_token(rest);
        match token {
            Some("&") | None => {
                match value.take().as_deref() {
                    Some([one]) if is_reference(one) => shown.push_str(&format!("{name}={one}")),
                    Some(value) if value.iter().any(|t| *t != "=") => shown.push_str(&format!("{name}={MASK}")),
                    None if name.is_empty() => {}
                    // One with no value may be the key, as in `with_masked_query`
                    _ => shown.push_str(MASK),
                }
                name.clear();
            }
            Some("=") if value.is_none() => value = Some(Vec::new()),
            Some(text) => match &mut value {
                Some(value) => value.push(text),
                None => name.push_str(text),
            },
        }
        let Some(token) = token else {
            return shown;
        };
        if token == "&" {
            shown.push('&');
        }
        rest = &rest[token.len()..];
    }
}

/// `template` as an error shows it. In TemplateRedirect's form an escaped `?` starts the query too.
fn in_message(template: &str, wire: bool) -> String {
    if wire {
        crate::uri::redacted(template).into_owned()
    } else {
        masked(template)
    }
}

/// The first of `text`: an escaped character, a reference or a character.
fn next_token(text: &str) -> Option<&str> {
    let mut chars = text.chars();
    let first = chars.next()?;
    let second = chars.next();
    let length = match (first, second) {
        ('\\', Some(escaped)) => 1 + escaped.len_utf8(),
        // One digit: which of the digits after it are part of the number, only the pattern tells
        ('$', Some(digit)) if digit.is_ascii_digit() => 2,
        ('{', _) => text.find('}').map_or(1, |close| close + 1),
        _ => first.len_utf8(),
    };
    Some(&text[..length])
}

/// Whether a token is a reference, not a character.
fn is_reference(token: &str) -> bool {
    token.len() > 1 && token.starts_with(['$', '{'])
}

fn flush(parts: &mut Vec<Part>, literal: &mut String, component: Component) {
    if !literal.is_empty() {
        parts.push(Part::Literal(std::mem::take(literal), component));
    }
}

/// The template's parts, its query, if it has one, checked so a request can never name a parameter.
pub fn rewrite_parts(pattern: &Regex, replacement: &str) -> Result<Vec<Part>, String> {
    let parts = parse(replacement, &Groups::of(pattern), false)?;
    let mut in_query = false;
    let mut in_value = false;
    let mut named = false;
    for part in &parts {
        match part {
            Part::QueryStart => in_query = true,
            _ if !in_query => {}
            Part::Data(_) => named |= !in_value,
            Part::Literal(text, _) => {
                for c in text.chars() {
                    if c == '&' || (c == '=' && !in_value) {
                        if !in_value && !named {
                            return Err("Every parameter after the ? needs a name: ?=x, ?&a=1 and ?a=1&&b=2 each have an empty one.".to_owned());
                        }
                        in_value = c == '=';
                        named = false;
                    } else {
                        named |= !in_value;
                    }
                }
            }
            Part::Group(..) | Part::Query(..) | Part::Host(..) if !in_value => {
                return Err("A capture, {query.NAME} or {host.NAME} after the ? must be in a parameter value (name=$1), so a request can not name a parameter.".to_owned());
            }
            Part::Group(..) | Part::Query(..) | Part::Host(..) => {}
        }
    }
    if in_query && !in_value {
        return Err(
            "The query of the replacement must end in a parameter value (name=...), where the rest of the path goes."
                .to_owned(),
        );
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(p: &str) -> Regex {
        Regex::new(p).unwrap()
    }

    #[test]
    fn group_numbers_take_digits_while_the_group_exists() {
        let p = pattern("/(a)(b)");
        assert!(parse("$12", &Groups::of(&p), true).is_ok());
        assert_eq!(
            parse("$3", &Groups::of(&p), true).unwrap_err(),
            "$3 needs a source pattern with that many groups."
        );
        assert_eq!(
            parse("$1", &Groups::none(), true).unwrap_err(),
            "$1 needs a source pattern with that many groups."
        );
    }

    #[test]
    fn named_groups_and_query_values() {
        let p = pattern("/(?<id>[0-9]+)");
        assert!(parse("/x/{id}?q={query.q}", &Groups::of(&p), true).is_ok());
        assert!(parse("{nope}", &Groups::of(&p), true).is_err());
        assert!(parse("{query.}", &Groups::of(&p), true).is_err());
    }

    #[test]
    fn a_shown_template_keeps_names_and_references() {
        for (template, shown) in [
            ("/x/$1", "/x/$1"),
            ("/x\\?a=b", "/x\\?a=b"),
            (
                "/{a}?a={query.a&b}&b=$1&c={a}pw&d=$pw&e={a}pw{b}&",
                "/{a}?a={query.a&b}&b=$1&c=******&d=******&e=******&",
            ),
            ("/x?key=first\\&hunter2=value&b=å", "/x?key=******&b=******"),
            ("/x?a\\=b=pw=pw&&pw", "/x?a\\=b=******&&******"),
            ("/x?a=$12345&b=\\$&c={pw&d=", "/x?a=******&b=******&c=******&******"),
            ("/x?a=pw\\", "/x?a=******"),
            ("/x?cHc==", "/x?******"),
        ] {
            assert_eq!(masked(template), shown, "{template}");
        }
        let p = pattern("/(.*)");
        for (refused, wire) in [
            ("/x?key=hunter2$$", false),
            ("/x?key=hunter2{", false),
            ("/x\\?key=hunter2$", true),
            ("/x\\?key=hunter2{", true),
        ] {
            let message = parse(refused, &Groups::of(&p), wire).unwrap_err();
            assert!(!message.contains("hunter2"), "{message}");
        }
    }

    #[test]
    fn a_rewrite_query_names_every_parameter() {
        let p = pattern("/(.*)");
        assert!(rewrite_parts(&p, "/x?a=$1").is_ok());
        assert!(rewrite_parts(&p, "/x?$1=a").is_err());
        assert!(rewrite_parts(&p, "/x?=a").is_err());
        assert!(rewrite_parts(&p, "/x?a").is_err());
        assert!(rewrite_parts(&p, "/x?a=1&\\&=2").is_ok());
    }
}
