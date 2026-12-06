//! HTTP in: the DTOs, their conversion into commands, and the status codes.
//!
//! A domain rule becomes its status here without a line of mapping: a blank name or an
//! unknown product is 400, more than in stock or paying twice is 409, each as problem
//! JSON (`application/problem+json`).

use axum::extract::{Path, State};
use chrono::{DateTime, Utc};
use jenny::rest::{ApiResult, Body, Ctx, Listing, Routes, StatusCode, Versioned};
use jenny::{DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::application::orders::{Orders, PlaceOrder};
use crate::application::products::{AddProduct, Products};
use crate::domain::model::order::{Order, OrderId, Quantity};
use crate::domain::model::product::{Product, ProductId, ProductName};

/// A product to add.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct ProductRequest {
    #[dto(tag = 1, not_empty, max_len = 120, example = "Teapot")]
    name: String,
    #[dto(tag = 2, max = 1_000_000, example = 2500)]
    price_cents: u32,
    #[dto(tag = 3, max = 1_000_000, example = 12)]
    stock: u32,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct ProductResponse {
    #[dto(tag = 1)]
    id: Uuid,
    #[dto(tag = 2)]
    name: String,
    #[dto(tag = 3)]
    price_cents: u32,
    #[dto(tag = 4)]
    stock: u32,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct ProductList {
    #[dto(tag = 1)]
    items: Vec<ProductResponse>,
}

/// The id of a product or an order just created.
#[derive(Debug, Default, Serialize, Dto)]
pub struct Created {
    #[dto(tag = 1)]
    id: Uuid,
}

/// One line of an order to place.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct LineRequest {
    #[dto(tag = 1)]
    product: Uuid,
    #[dto(tag = 2, min = 1, max = 100, example = 2)]
    quantity: u32,
}

/// An order to place.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct OrderRequest {
    #[dto(tag = 1)]
    lines: Vec<LineRequest>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct LineResponse {
    #[dto(tag = 1)]
    product: Uuid,
    #[dto(tag = 2)]
    quantity: u32,
    #[dto(tag = 3)]
    unit_price_cents: u32,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct OrderResponse {
    #[dto(tag = 1)]
    id: Uuid,
    #[dto(tag = 2)]
    lines: Vec<LineResponse>,
    /// `placed`, `paid` or `cancelled`.
    #[dto(tag = 3)]
    status: String,
    #[dto(tag = 4)]
    placed_at: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct OrderList {
    #[dto(tag = 1)]
    items: Vec<OrderResponse>,
}

impl From<&Product> for ProductResponse {
    fn from(product: &Product) -> Self {
        Self {
            id: product.id().as_uuid(),
            name: product.name().to_string(),
            price_cents: product.price_cents(),
            stock: product.stock(),
        }
    }
}

impl From<&Order> for OrderResponse {
    fn from(order: &Order) -> Self {
        Self {
            id: order.id().as_uuid(),
            lines: order
                .lines()
                .iter()
                .map(|line| LineResponse {
                    product: line.product.as_uuid(),
                    quantity: line.quantity.get(),
                    unit_price_cents: line.unit_price_cents,
                })
                .collect(),
            status: order.status().as_str().to_string(),
            placed_at: order.placed_at(),
        }
    }
}

impl TryFrom<ProductRequest> for AddProduct {
    type Error = DomainError;

    fn try_from(dto: ProductRequest) -> Result<Self, Self::Error> {
        dto.validate()?;
        Ok(AddProduct {
            name: ProductName::new(dto.name)?,
            price_cents: dto.price_cents,
            stock: dto.stock,
        })
    }
}

impl TryFrom<OrderRequest> for PlaceOrder {
    type Error = DomainError;

    fn try_from(dto: OrderRequest) -> Result<Self, Self::Error> {
        let lines = dto
            .lines
            .into_iter()
            .map(|line| {
                line.validate()?;
                Ok((
                    ProductId::from_uuid(line.product),
                    Quantity::new(line.quantity)?,
                ))
            })
            .collect::<Result<_, DomainError>>()?;
        Ok(PlaceOrder { lines })
    }
}

async fn list_products(
    State(products): State<Products>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<ProductList>> {
    let found = products.list(&listing, &cx).await?;
    Ok(Body(ProductList {
        items: found.iter().map(ProductResponse::from).collect(),
    }))
}

async fn add_product(
    State(products): State<Products>,
    cx: Ctx,
    Body(dto): Body<ProductRequest>,
) -> ApiResult<(StatusCode, Body<Created>)> {
    let id = products.add(dto.try_into()?, &cx).await?;
    Ok((StatusCode::CREATED, Body(Created { id: id.as_uuid() })))
}

async fn fetch_product(
    State(products): State<Products>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<ProductResponse>>> {
    let product = products.fetch(ProductId::from_uuid(id), &cx).await?;
    Ok(Versioned::new(
        product.version(),
        Body(ProductResponse::from(&*product)),
    ))
}

async fn list_orders(
    State(orders): State<Orders>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<OrderList>> {
    let found = orders.list(&listing, &cx).await?;
    Ok(Body(OrderList {
        items: found.iter().map(OrderResponse::from).collect(),
    }))
}

async fn place_order(
    State(orders): State<Orders>,
    cx: Ctx,
    Body(dto): Body<OrderRequest>,
) -> ApiResult<(StatusCode, Body<Created>)> {
    let id = orders.place(dto.try_into()?, &cx).await?;
    Ok((StatusCode::CREATED, Body(Created { id: id.as_uuid() })))
}

async fn fetch_order(
    State(orders): State<Orders>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<OrderResponse>>> {
    let order = orders.fetch(OrderId::from_uuid(id), &cx).await?;
    Ok(Versioned::new(
        order.version(),
        Body(OrderResponse::from(&*order)),
    ))
}

async fn pay_order(
    State(orders): State<Orders>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    orders.pay(OrderId::from_uuid(id), &cx).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /products?filter=name:contains:tea&sort=-price_cents`, and the rest.
pub fn products(products: Products) -> Routes {
    Routes::new("products")
        .describe("The catalogue: a row per product, a column per field")
        .get("/products", list_products)
        .post("/products", add_product)
        .get("/products/{id}", fetch_product)
        .with_state(products)
}

/// `GET /orders?filter=status:eq:placed&sort=placed_at`, and the rest.
pub fn orders(orders: Orders) -> Routes {
    Routes::new("orders")
        .describe("Orders: a jsonb document each, placed, paid or cancelled")
        .get("/orders", list_orders)
        .post("/orders", place_order)
        .get("/orders/{id}", fetch_order)
        .post("/orders/{id}/pay", pay_order)
        .with_state(orders)
}
