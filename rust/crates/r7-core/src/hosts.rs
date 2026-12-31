//! The host names a `Host` predicate takes: written out, or with a `{name}` in place of a label,
//! which a template then uses as `{host.name}`.

/// The most characters a DNS label has.
const MAX_LABEL: usize = 63;

/// One entry of `hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostName {
    /// Without brackets or a trailing dot.
    Exact(String),
    /// With at least one [`Label::Named`].
    Pattern(Vec<Label>),
}

/// What stands between two dots of a pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Label {
    Written(String),
    Named(String),
}

impl HostName {
    /// The entry `name`, or why it can be no request's host.
    pub fn parse(name: &str) -> Result<HostName, &'static str> {
        let name = normalise(name);
        if !name.contains(['{', '}']) {
            return if r7_config::validation::is_host_name(name) {
                Ok(HostName::Exact(name.to_owned()))
            } else {
                Err(
                    "must be a host name or an IP address, without a scheme, port or path: the port is not compared, a name outside ASCII is written as xn--..., and a wildcard as a name in braces, such as '{tenant}.example.com'",
                )
            };
        }
        let mut labels = Vec::new();
        for label in name.split('.') {
            let named = label.strip_prefix('{').and_then(|l| l.strip_suffix('}'));
            let label = match named {
                Some(name) if !is_name(name) => {
                    return Err(
                        "must name a wildcard with letters, digits and '_', a letter first, such as '{tenant}'",
                    );
                }
                Some(name) => Label::Named(name.to_owned()),
                None if label.contains(['{', '}']) => {
                    return Err(
                        "must have each wildcard between two dots: '{tenant}.example.com', never 'app-{tenant}.example.com'",
                    );
                }
                None if !label.bytes().all(|b| is_label_byte(b) || b == b'_') || label.is_empty() => {
                    return Err(
                        "must have only letters, digits, '-' and '_' around its wildcards, without a scheme, port or path: the port is not compared",
                    );
                }
                None => Label::Written(label.to_owned()),
            };
            if matches!(label, Label::Named(_)) && labels.contains(&label) {
                return Err("must not use one wildcard name twice");
            }
            labels.push(label);
        }
        // `{a}.{b}` would take any host of two labels
        if matches!(labels.last(), Some(Label::Named(_))) {
            return Err("must have its last label written out: '{tenant}.example.com', never 'example.{tenant}'");
        }
        Ok(HostName::Pattern(labels))
    }

    /// Whether it is `host`, a request's without its port, brackets and trailing dot.
    pub fn matches(&self, host: &str) -> bool {
        match self {
            HostName::Exact(name) => name.eq_ignore_ascii_case(host),
            HostName::Pattern(labels) => {
                let mut given = host.split('.');
                labels.iter().all(|label| {
                    given.next().is_some_and(|given| match label {
                        Label::Written(label) => label.eq_ignore_ascii_case(given),
                        Label::Named(_) => is_wildcard_label(given),
                    })
                }) && given.next().is_none()
            }
        }
    }

    /// The names of its wildcards.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        let labels = match self {
            HostName::Exact(_) => &[],
            HostName::Pattern(labels) => labels.as_slice(),
        };
        labels.iter().filter_map(|label| match label {
            Label::Named(name) => Some(name.as_str()),
            Label::Written(_) => None,
        })
    }

    /// The label of `host` that its wildcard `name` stands for.
    fn label<'h>(&self, name: &str, host: &'h str) -> Option<&'h str> {
        let HostName::Pattern(labels) = self else {
            return None;
        };
        let at = labels
            .iter()
            .position(|label| matches!(label, Label::Named(n) if n == name))?;
        host.split('.').nth(at)
    }
}

/// The label of `host` that `{host.name}` stands for on a route that requires each of `lists`: the
/// first entry that matches gives it. In lower case, as DNS takes no notice of case but a path does:
/// two spellings of one host must not become two paths.
pub fn label(lists: &[Vec<HostName>], name: &str, host: &str) -> Option<String> {
    lists
        .iter()
        .filter(|list| list.iter().any(|entry| entry.names().any(|n| n == name)))
        .find_map(|list| list.iter().find(|entry| entry.matches(host))?.label(name, host))
        .map(str::to_ascii_lowercase)
}

/// Whether every host that `list` takes has a label for `name`.
pub fn always_names(list: &[HostName], name: &str) -> bool {
    !list.is_empty() && list.iter().all(|entry| entry.names().any(|n| n == name))
}

/// An IPv6 literal without its brackets, a name without its trailing dot.
pub(crate) fn normalise(host: &str) -> &str {
    let name = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    match name.strip_suffix('.') {
        Some(stripped) if name.len() > 1 => stripped,
        _ => name,
    }
}

fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_label_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

/// Narrower than what a `Host` may hold: a label goes into a path as it is, where a `%2F`, a `;` or
/// a `&` would mean something.
fn is_wildcard_label(label: &str) -> bool {
    (1..=MAX_LABEL).contains(&label.len()) && label.bytes().all(is_label_byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(name: &str) -> HostName {
        HostName::parse(name).unwrap()
    }

    #[test]
    fn a_wildcard_is_one_label_that_is_safe_in_a_path() {
        let pattern = host("{service}.tenant-a.example.com.");
        for matching in [
            "orders.tenant-a.example.com",
            "ORDERS-2.Tenant-A.Example.COM",
            "7.tenant-a.example.com",
        ] {
            assert!(pattern.matches(matching), "{matching}");
        }
        let long = format!("{}.tenant-a.example.com", "a".repeat(64));
        for other in [
            "tenant-a.example.com",
            ".tenant-a.example.com",
            "a.b.tenant-a.example.com",
            "orders.tenant-b.example.com",
            "orders.tenant-a.example.com.",
            "orders.tenant-a.example.com.evil.com",
            "a%2Fb.tenant-a.example.com",
            "%2e%2e.tenant-a.example.com",
            "a;b.tenant-a.example.com",
            "a&b.tenant-a.example.com",
            "a_b.tenant-a.example.com",
            "",
            &long,
        ] {
            assert!(!pattern.matches(other), "{other}");
        }
        assert!(pattern.matches(&long[1..]));
    }

    #[test]
    fn the_entry_that_matches_gives_the_label() {
        let lists = [
            vec![host("example.org"), host("{x}.example.org")],
            vec![host("{a}.{b}.example.com"), host("{b}.example.net")],
        ];
        assert_eq!(label(&lists, "a", "One.Two.example.com").as_deref(), Some("one"));
        assert_eq!(label(&lists, "b", "One.Two.example.com").as_deref(), Some("two"));
        assert_eq!(label(&lists, "b", "one.example.net").as_deref(), Some("one"));
        assert_eq!(label(&lists, "a", "one.example.net"), None);
        assert_eq!(label(&lists, "b", "other.example.edu"), None);
        assert_eq!(label(&lists, "c", "one.example.net"), None);
        assert!(always_names(&lists[1], "b"));
        assert!(!always_names(&lists[1], "a"));
        assert!(!always_names(&lists[0], "x"));
        assert!(!always_names(&[], "x"));
    }

    #[test]
    fn a_pattern_that_says_too_little_or_nothing_is_refused() {
        for refused in [
            "{a}",
            "{a}.{b}",
            "example.{a}",
            "app-{a}.example.com",
            "{a}{b}.example.com",
            "{}.example.com",
            "{a-b}.example.com",
            "{1}.example.com",
            "{a.example.com",
            "a}.example.com",
            "{a}.{a}.example.com",
            "{a}..example.com",
            "{a}.example.com:8080",
            "https://{a}.example.com",
            "{a}.*.example.com",
            "*.example.com",
        ] {
            assert!(HostName::parse(refused).is_err(), "{refused}");
        }
        assert_eq!(host("[::1]"), HostName::Exact("::1".to_owned()));
        assert_eq!(host("example.com."), HostName::Exact("example.com".to_owned()));
    }
}
