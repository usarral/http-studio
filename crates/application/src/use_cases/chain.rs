//! Running first the requests another one reads its values from.
//!
//! `{{login.response.body.$.token}}` needs `login` to have answered, and every
//! `hts run` is a new process that remembers nothing. So the engine runs it: a
//! request that depends on another works the same from a script, from CI and
//! from an editor, with nobody having to know the order.
//!
//! Each dependency runs once per execution, however many values are read from
//! it: two logins would give two tokens for one request.

use std::collections::BTreeMap;
use std::sync::Arc;

use http_studio_domain::{DomainError, Exchange, RequestId, ResolvedRequest};

use crate::error::ApplicationError;
use crate::use_cases::preparation::{Draft, RequestPreparer};
use crate::use_cases::send_request::SendRequestInput;

/// The first status that means the dependency did not do its job.
///
/// Redirects are below it on purpose: with `# @no-redirect`, the `Location` of
/// a 302 is precisely the value one wants to read.
const FIRST_ERROR_STATUS: u16 = 400;

/// What has to be sent next.
#[derive(Debug)]
pub(crate) enum Step {
    /// A request the asked-for one reads its values from. Its exchange goes
    /// back through [`Chain::answered`].
    Dependency(ResolvedRequest),
    /// The request that was asked for, with everything it needed.
    Ready(ResolvedRequest),
}

/// The state of one execution's dependencies.
///
/// It decides and never sends: that keeps the order testable on its own, and
/// leaves the caller free to announce each request before it leaves.
pub(crate) struct Chain {
    preparer: Arc<RequestPreparer>,
    input: SendRequestInput,
    /// Requests waiting for one another; the one asked for is at the bottom.
    pending: Vec<Draft>,
    /// The exchanges of the dependencies that already ran.
    answered: BTreeMap<RequestId, Exchange>,
}

impl Chain {
    /// Starts from the request that was asked for.
    pub(crate) async fn start(
        preparer: Arc<RequestPreparer>,
        input: SendRequestInput,
    ) -> Result<Self, ApplicationError> {
        let draft = preparer.draft(&input).await?;

        Ok(Self {
            preparer,
            input,
            pending: vec![draft],
            answered: BTreeMap::new(),
        })
    }

    /// Finds out what has to be sent next.
    pub(crate) async fn next(&mut self) -> Result<Step, ApplicationError> {
        loop {
            let is_dependency = self.pending.len() > 1;
            let Some(draft) = self.pending.last_mut() else {
                // `answered` only ever removes dependencies, so the request
                // asked for is always there.
                return Err(ApplicationError::RequestNotFound {
                    id: self.input.request_id.to_string(),
                });
            };

            let (request, placeholder) = match draft.resolve() {
                Ok(request) if is_dependency => return Ok(Step::Dependency(request)),
                Ok(request) => return Ok(Step::Ready(request)),
                Err(DomainError::ResponseNeeded {
                    request,
                    placeholder,
                }) => (request, placeholder),
                Err(error) => return Err(error.into()),
            };

            let id = self.preparer.sibling(draft.id(), &request).await?;

            if let Some(exchange) = self.answered.get(&id) {
                draft.supply(&placeholder, exchange)?;
                continue;
            }

            if self.pending.iter().any(|waiting| waiting.id() == &id) {
                let mut chain: Vec<String> = self
                    .pending
                    .iter()
                    .map(|waiting| waiting.id().to_string())
                    .collect();
                chain.push(id.to_string());
                return Err(DomainError::CircularReference { chain }.into());
            }

            // Same environment, overrides and TLS setting: logging in against
            // one environment to call another would be a baffling 401.
            let input = SendRequestInput {
                request_id: id,
                ..self.input.clone()
            };
            self.pending.push(self.preparer.draft(&input).await?);
        }
    }

    /// Takes the exchange of the dependency [`Chain::next`] asked for.
    ///
    /// # Errors
    ///
    /// [`ApplicationError::Dependency`] when it answered with an error. Going
    /// on would report a missing `token` in a body that is really a 401.
    pub(crate) fn answered(&mut self, exchange: Exchange) -> Result<(), ApplicationError> {
        let id = exchange.request.id.clone();

        if exchange.head.status >= FIRST_ERROR_STATUS {
            return Err(ApplicationError::dependency(
                &id,
                format!("it answered {}", exchange.head.status),
            ));
        }

        if self.pending.len() > 1 {
            self.pending.pop();
        }
        self.answered.insert(id, exchange);
        Ok(())
    }
}
