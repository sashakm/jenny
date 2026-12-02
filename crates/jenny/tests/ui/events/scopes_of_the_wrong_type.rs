use jenny::DomainEvent;

#[derive(serde::Serialize, DomainEvent)]
#[event(scopes = tenant)]
struct NoteFiled {
    tenant: u32,
}

fn main() {}
