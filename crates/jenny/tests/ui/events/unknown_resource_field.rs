use jenny::DomainEvent;

#[derive(serde::Serialize, DomainEvent)]
#[event(resource = note)]
struct NoteFiled {
    id: u32,
}

fn main() {}
