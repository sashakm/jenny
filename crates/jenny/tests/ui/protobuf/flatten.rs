use jenny::Dto;
use serde::Deserialize;

#[derive(Default, Deserialize, Dto)]
struct Meta {
    #[dto(tag = 1)]
    author: String,
}

#[derive(Default, Deserialize, Dto)]
struct Note {
    #[dto(tag = 1)]
    title: String,
    #[dto(tag = 2)]
    #[serde(flatten)]
    meta: Meta,
}

fn main() {}
