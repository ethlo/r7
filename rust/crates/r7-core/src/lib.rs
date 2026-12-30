//! r7's engine: `routes.yaml` as written, the predicates and filters it names, and the routes
//! built from it, held to the Java gateway's behaviour by the files in `compat/`.

pub mod build;
pub mod check;
pub mod extensions;
pub mod filters;
mod names;
pub mod predicates;
pub mod redaction;
pub mod regex;
pub mod routes;
pub mod uri;
pub mod view;
