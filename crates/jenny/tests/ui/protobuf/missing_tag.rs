use jenny::Dto;

#[derive(Default, Dto)]
struct Note {
    #[dto(tag = 1)]
    title: String,
    body: String,
}

fn main() {}
