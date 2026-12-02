use jenny::Dto;

#[derive(Default, Dto)]
#[dto(reserved(2, "summary"))]
struct Note {
    #[dto(tag = 1)]
    title: String,
    #[dto(tag = 2)]
    body: String,
}

fn main() {}
