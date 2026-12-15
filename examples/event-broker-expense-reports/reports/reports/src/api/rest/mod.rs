//! The api role's REST transport: the report routes, the page's sign-in
//! settings route and the page's two files, `GET /` and `GET /app.js`, their
//! bodies and how a refusal reads on the wire. Every decision is the
//! domain's.

mod dto;
mod error;
mod feed;
mod feed_cursor;
mod page;
mod reads;
mod routes;
mod sign_in;
mod submit;

pub use routes::register_routes;
