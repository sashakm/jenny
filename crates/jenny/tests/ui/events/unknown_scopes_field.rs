use jenny::domain::ScopeId;
use jenny::{Aggregate, DomainEvent};

#[derive(serde::Serialize, DomainEvent)]
#[event(scopes = tenant)]
struct NoteFiled {
    id: u32,
    scopes: Vec<ScopeId>,
}

#[derive(serde::Serialize, serde::Deserialize, Aggregate)]
#[aggregate(scopes = scope)]
struct Note {
    id: u32,
    scopes: Vec<ScopeId>,
}

fn main() {}
