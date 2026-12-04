//! `eventctl topic ...`: the topics the broker serves to the caller.

use event_broker_sdk::EventBrokerApi;
use event_broker_sdk::EventTypeQuery;
use event_broker_sdk::TopicQuery;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::context::ResolvedContext;
use crate::exit::{CliError, StdoutWriteError};
use crate::output::{TopicDetail, TopicListing};
use crate::transport::CallLog;

use super::type_;

/// The `topic` commands, run against one resolved context.
#[derive(Debug, Clone)]
pub struct TopicCommand {
    context: ResolvedContext,
    log: CallLog,
}

impl TopicCommand {
    /// The commands for `context`, logging each call when `log` is on.
    #[must_use]
    pub const fn new(context: ResolvedContext, log: CallLog) -> Self {
        Self { context, log }
    }

    /// `topic list`: every topic the broker lists for the caller, all pages,
    /// written to `out` in the context's format and flushed.
    ///
    /// # Errors
    ///
    /// [`CliError::Broker`] when the broker refuses or cannot be reached;
    /// [`CliError::Output`] when `out` cannot be written.
    pub async fn list(&self, out: &mut (impl AsyncWrite + Unpin)) -> Result<(), CliError> {
        let broker = self.context.broker().connect()?;
        let ctx = self
            .context
            .identity()
            .security_context(self.context.credential().bearer())?;
        let mut topics = Vec::new();
        let mut query = TopicQuery::new();
        loop {
            let page = self
                .log
                .call("list_topics", broker.list_topics(&ctx, query.clone()))
                .await?;
            topics.extend(page.items);
            let Some(cursor) = page.next_cursor else {
                break;
            };
            query.cursor = Some(cursor);
        }
        let text = TopicListing::from(topics.as_slice()).render(self.context.output())?;
        out.write_all(text.as_bytes())
            .await
            .map_err(StdoutWriteError::new)?;
        out.flush().await.map_err(StdoutWriteError::new)?;
        Ok(())
    }

    /// `topic describe`: one topic by id and the event types declared on it,
    /// written to `out` in the context's format and flushed.
    ///
    /// # Errors
    ///
    /// [`CliError::NotFound`] when no topic the broker lists has this id -
    /// the topic is not loaded, or the caller may not read it, or the id is
    /// no GTS instance id -, decided before the event types are read;
    /// [`CliError::Broker`] when the broker refuses or cannot be reached;
    /// [`CliError::Output`] when `out` cannot be written.
    pub async fn describe(
        &self,
        id: &str,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        let query = type_::topic_query(id).ok_or_else(|| CliError::NotFound(id.to_owned()))?;
        let broker = self.context.broker().connect()?;
        let ctx = self
            .context
            .identity()
            .security_context(self.context.credential().bearer())?;
        let page = self
            .log
            .call("list_topics", broker.list_topics(&ctx, query))
            .await?;
        let Some(topic) = page.items.first() else {
            return Err(CliError::NotFound(id.to_owned()));
        };
        let mut types = Vec::new();
        let mut query = EventTypeQuery::new().topic(topic.id.clone());
        loop {
            let page = self
                .log
                .call(
                    "list_event_types",
                    broker.list_event_types(&ctx, query.clone()),
                )
                .await?;
            types.extend(page.items);
            let Some(cursor) = page.next_cursor else {
                break;
            };
            query.cursor = Some(cursor);
        }
        let detail = TopicDetail::new(topic, type_::rows_of_topic(&types, topic));
        let text = detail.render(self.context.output())?;
        out.write_all(text.as_bytes())
            .await
            .map_err(StdoutWriteError::new)?;
        out.flush().await.map_err(StdoutWriteError::new)?;
        Ok(())
    }
}
