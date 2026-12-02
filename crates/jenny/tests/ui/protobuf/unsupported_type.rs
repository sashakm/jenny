use jenny::Dto;

#[derive(Default, Dto)]
struct Note {
    #[dto(tag = 1)]
    title: String,
    #[dto(tag = 2)]
    priority: u8,
}

fn main() {}
