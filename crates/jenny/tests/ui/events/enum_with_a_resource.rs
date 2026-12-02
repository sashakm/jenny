use jenny::DomainEvent;

#[derive(serde::Serialize, DomainEvent)]
#[event(resource = id)]
enum NoteEvent {
    Filed { id: u32 },
}

fn main() {}
