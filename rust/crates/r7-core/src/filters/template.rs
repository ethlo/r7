//! The replacement syntax of RewritePath and TemplateRedirect, as Java's `ReplacementTemplate`
//! parses it: `$1` for a numbered group, `{name}` for a named one, `{query.NAME}` for a query
//! parameter and `\x` for the literal character x. Only what loading checks is here: the parts
//! and the refusals.

use fancy_regex::Regex;

const QUERY_PREFIX: &str = "{query.";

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

/// One piece of a parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// Text written in the template.
    Literal(String),
    /// A capture group, or a query parameter of the request.
    Capture,
    /// The unescaped `?` of a decoded template, where the query starts.
    QueryStart,
    /// An escaped character in the query of a decoded template: text, never structure.
    Data,
}

/// Java's `ReplacementTemplate.parse`: the parts of `template`, or the message naming its
/// mistake. `wire` is TemplateRedirect's form, sent as written; RewritePath's is decoded, and its
/// first unescaped `?` starts the query.
pub fn parse(template: &str, groups: &Groups, wire: bool) -> Result<Vec<Part>, String> {
    let chars: Vec<char> = template.chars().collect();
    let group_count = groups.count();
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut in_query = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() && in_query {
            flush(&mut parts, &mut literal);
            parts.push(Part::Data);
            i += 2;
        } else if c == '\\' && i + 1 < chars.len() {
            literal.push(chars[i + 1]);
            i += 2;
        } else if c == '$' {
            if chars.get(i + 1) == Some(&'{') {
                return Err("Write a named group as {name}, not $${name}.".to_owned());
            }
            let Some(mut reference) = chars.get(i + 1).and_then(|d| d.to_digit(10)).map(|d| d as usize) else {
                return Err(format!(
                    "Illegal group reference in: {template} (write \\$ for a literal $)"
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
            flush(&mut parts, &mut literal);
            parts.push(Part::Capture);
        } else if c == '{' {
            let Some(close) = chars[i..].iter().position(|c| *c == '}').map(|p| p + i) else {
                return Err(format!(
                    "Unterminated {{ in: {template} (write \\{{ for a literal brace)"
                ));
            };
            let name: String = chars[i + 1..close].iter().collect();
            flush(&mut parts, &mut literal);
            let is_query = name
                .strip_prefix(&QUERY_PREFIX[1..])
                .is_some_and(|parameter| !parameter.is_empty());
            if !is_query && groups.named(&name).is_none() {
                return Err(format!(
                    "{{{name}}} needs a source pattern with that named group (write \\{{ for a literal brace)."
                ));
            }
            parts.push(Part::Capture);
            i = close + 1;
        } else if !wire && c == '?' && !in_query {
            flush(&mut parts, &mut literal);
            parts.push(Part::QueryStart);
            in_query = true;
            i += 1;
        } else {
            literal.push(c);
            i += 1;
        }
    }
    parts.push(Part::Literal(literal));
    Ok(parts)
}

fn flush(parts: &mut Vec<Part>, literal: &mut String) {
    if !literal.is_empty() {
        parts.push(Part::Literal(std::mem::take(literal)));
    }
}

/// Java's `RewritePathFactory.parts`: the template's parts, its query, if it has one, checked so
/// a request can never name a parameter.
pub fn rewrite_parts(pattern: &Regex, replacement: &str) -> Result<Vec<Part>, String> {
    let parts = parse(replacement, &Groups::of(pattern), false)?;
    let mut in_query = false;
    let mut in_value = false;
    let mut named = false;
    for part in &parts {
        match part {
            Part::QueryStart => in_query = true,
            _ if !in_query => {}
            Part::Data => named |= !in_value,
            Part::Literal(text) => {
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
            Part::Capture if !in_value => {
                return Err("A capture or {query.NAME} after the ? must be in a parameter value (name=$1), so a request can not name a parameter.".to_owned());
            }
            Part::Capture => {}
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
    fn a_rewrite_query_names_every_parameter() {
        let p = pattern("/(.*)");
        assert!(rewrite_parts(&p, "/x?a=$1").is_ok());
        assert!(rewrite_parts(&p, "/x?$1=a").is_err());
        assert!(rewrite_parts(&p, "/x?=a").is_err());
        assert!(rewrite_parts(&p, "/x?a").is_err());
        assert!(rewrite_parts(&p, "/x?a=1&\\&=2").is_ok());
    }
}
