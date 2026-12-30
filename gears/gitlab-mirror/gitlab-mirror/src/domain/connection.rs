use toolkit_macros::domain_model;

#[domain_model]
#[derive(Debug, Clone)]
pub struct Connection {
    pub name: String,
    pub server_url: String,
}
