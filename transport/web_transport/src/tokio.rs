//! For backends on tokio: sessions whose driver runs as a tokio task.

use std::fmt::Display;

use moq_core_async::{MoqSession, Requests};
use web_transport_trait::poll::Session;

use crate::tasks::Task;
use crate::ConnectError;

/// [`crate::tasks::Spawn`] on tokio.
pub fn spawn(task: Task) {
    tokio::spawn(task);
}

/// [`crate::connect`], the driver spawned.
pub async fn connect<S: Session + Send + 'static>(session: S) -> Result<(MoqSession, Requests), ConnectError>
where
    S::SendStream: Send,
    S::RecvStream: Send,
{
    let (session, requests, driver) = crate::connect(session).await?;
    tokio::spawn(driver);
    Ok((session, requests))
}

/// [`crate::accept`], the driver spawned.
pub fn accept<S: Session + Send + 'static>(session: S) -> Result<(MoqSession, Requests), ConnectError>
where
    S::SendStream: Send,
    S::RecvStream: Send,
{
    let (session, requests, driver) = crate::accept(session)?;
    tokio::spawn(driver);
    Ok((session, requests))
}

/// [`crate::accepted`], the driver spawned.
pub fn accepted<S: Session + Send + 'static, E: Display + 'static>(attempt: Result<S, E>) -> Option<(MoqSession, Requests)>
where
    S::SendStream: Send,
    S::RecvStream: Send,
{
    let (session, requests, driver) = crate::accepted(attempt)?;
    tokio::spawn(driver);
    Some((session, requests))
}
