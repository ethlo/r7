//! The filters and predicates that are not r7's own: what the program was built with, by name.
//! `r7-server` says what they are; here they are only known, created and handed on.

use std::any::Any;
use std::sync::{Arc, OnceLock};

use r7_config::validation::Validation;
use r7_config::yaml::Node;

use crate::filters::{self, DeclarationLevel};
use crate::predicates;

/// A filter or predicate as its crate made it, for `r7-server` to run.
pub type Instance = Arc<dyn Any + Send + Sync>;

/// Reads the settings and creates the instance, with the line the management port shows for it;
/// `None` with the problems reported.
pub type Create = fn(&Node, &mut Validation) -> Option<(Instance, String)>;

pub struct FilterType {
    pub name: &'static str,
    pub levels: &'static [DeclarationLevel],
    pub create: Create,
}

pub struct PredicateType {
    pub name: &'static str,
    /// Whether it tests a response, and not the request
    pub response: bool,
    pub create: Create,
}

#[derive(Default)]
pub struct Extensions {
    pub filters: Vec<FilterType>,
    pub predicates: Vec<PredicateType>,
}

static INSTALLED: OnceLock<Extensions> = OnceLock::new();

/// Names no predicate may have: a condition's own words.
const RESERVED: [&str; 4] = ["and", "or", "not", predicates::LEG];

impl Extensions {
    /// Makes these known to every configuration read from now on. Once in a process, before any.
    pub fn install(self) -> Result<(), String> {
        let filters: Vec<&str> = self.filters.iter().map(|f| f.name).collect();
        let predicates: Vec<&str> = self.predicates.iter().map(|p| p.name).collect();
        unique("filter", &filters, &filters::NAMES)?;
        unique("predicate", &predicates, &predicates::built_in())?;
        INSTALLED
            .set(self)
            .map_err(|_| "Filters and predicates can be installed only once".to_owned())
    }
}

fn unique(kind: &str, names: &[&str], own: &[&str]) -> Result<(), String> {
    for (i, name) in names.iter().enumerate() {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(format!("A {kind}'s name must be letters and digits, not '{name}'"));
        }
        if RESERVED.contains(name) {
            return Err(format!("A {kind} cannot be named '{name}', which r7 reserves"));
        }
        if own.contains(name) {
            return Err(format!("r7 has a {kind} named '{name}' itself"));
        }
        if names[..i].contains(name) {
            return Err(format!("Two {kind}s are named '{name}'"));
        }
    }
    Ok(())
}

pub fn filters() -> &'static [FilterType] {
    INSTALLED.get().map_or(&[], |e| &e.filters)
}

pub fn predicates() -> &'static [PredicateType] {
    INSTALLED.get().map_or(&[], |e| &e.predicates)
}

pub fn filter(name: &str) -> Option<&'static FilterType> {
    filters().iter().find(|f| f.name == name)
}

pub fn predicate(name: &str) -> Option<&'static PredicateType> {
    predicates().iter().find(|p| p.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_plain_and_used_once() {
        assert_eq!(unique("filter", &["BlockToken", "Geo"], &filters::NAMES), Ok(()));
        for (names, problem) in [
            (&["Block Token"][..], "letters and digits"),
            (&[""], "letters and digits"),
            (&["not"], "reserves"),
            (&["RateLimiter"], "itself"),
            (&["Geo", "Geo"], "Two filters"),
        ] {
            let refused = unique("filter", names, &filters::NAMES).expect_err("refused");
            assert!(refused.contains(problem), "{refused}");
        }
    }
}
