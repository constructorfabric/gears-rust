use futures::future::{BoxFuture, join_all};

use crate::domain::error::DomainError;
use crate::domain::ports::github::{FetchOptions, GithubPort};

pub type PageRequest<'a, L> = BoxFuture<'a, Result<L, DomainError>>;
pub type PageRequestFetcher<'a, L> =
    Box<dyn Fn(Option<String>) -> PageRequest<'a, L> + Send + Sync + 'a>;

pub async fn fetch_batch<L>(
    github: &dyn GithubPort,
    options: &FetchOptions,
    urls: &[Option<String>],
    fetch_page: &PageRequestFetcher<'_, L>,
) -> Result<Vec<Result<L, DomainError>>, DomainError> {
    let requests = u32::try_from(urls.len()).unwrap_or(u32::MAX);
    github.wait_for_answer_room(requests, options).await?;
    Ok(join_all(urls.iter().cloned().map(fetch_page)).await)
}
