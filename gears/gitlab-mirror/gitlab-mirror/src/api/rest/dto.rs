use crate::domain::connection::Connection;

#[derive(Debug)]
#[toolkit_macros::api_dto(response)]
pub struct GitlabMirrorHealthDto {
    pub gear: String,
    pub version: String,
}

#[derive(Debug)]
#[toolkit_macros::api_dto(response)]
pub struct ConnectionDto {
    pub name: String,
    pub server_url: String,
}

impl From<Connection> for ConnectionDto {
    fn from(connection: Connection) -> Self {
        Self {
            name: connection.name,
            server_url: connection.server_url,
        }
    }
}
