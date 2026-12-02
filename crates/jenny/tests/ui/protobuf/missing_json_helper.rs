use jenny::Dto;

#[derive(Default, Dto)]
struct Upload {
    #[dto(tag = 1)]
    content: Vec<u8>,
}

fn main() {}
