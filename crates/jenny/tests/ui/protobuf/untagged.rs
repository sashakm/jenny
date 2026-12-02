use jenny::Dto;
use serde::Deserialize;

#[derive(Deserialize, Dto)]
#[serde(untagged)]
enum Body {
    #[dto(tag = 1)]
    Text(String),
    #[dto(tag = 2)]
    Number(i64),
}

fn main() {}
