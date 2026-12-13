//! Request-id middleware, re-exported from [`toolkit_http_middleware::request_id`]
//! so the `OoP` server and the gateway share one implementation. Kept at this
//! path for existing callers.

pub use toolkit_http_middleware::request_id::{
    MakeReqId, XRequestId, header, layer_request_id, push_req_id_to_extensions,
};
