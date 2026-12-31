//! The shared step: locating a request and resolving it against its variables.
//!
//! Sending and previewing need exactly the same work up to the moment the
//! socket opens. Extracting it here is what guarantees that the preview the
//! user sees is, byte for byte, what will be sent: there are not two code paths
//! that could drift apart.

use std::sync::Arc;

use http_studio_domain::{
    DomainError, Environment, Exchange, RequestId, ResolvedRequest, ResponseReference,
    VariableContext, VariableScope, escape_placeholders, resolver,
};

use crate::context::build_variable_context;
use crate::error::ApplicationError;
use crate::ports::{
    CollectionRepository, DynamicSource, EnvironmentRepository, LocatedRequest, SecretProvider,
};
use crate::use_cases::send_request::SendRequestInput;

/// The result of preparing a request.
///
/// The [`VariableContext`] comes back too, so UIs can explain where each value
/// came from without redoing the work of assembling it.
#[derive(Debug)]
pub struct RequestPreparation {
    /// The request, ready to send.
    pub request: ResolvedRequest,
    /// The variable context used during resolution.
    pub context: VariableContext,
    /// The environment applied, when one was asked for.
    pub environment: Option<Environment>,
}

/// A request with its variables assembled, not resolved yet.
///
/// Resolving is a separate step because it may take several attempts: a request
/// that reads another's response is only complete once that one has answered.
pub(crate) struct Draft {
    located: LocatedRequest,
    context: VariableContext,
    environment: Option<Environment>,
    insecure_tls: bool,
}

impl Draft {
    /// The identifier of the request being prepared.
    pub(crate) fn id(&self) -> &RequestId {
        &self.located.definition.id
    }

    /// Resolves the request with the values known so far.
    pub(crate) fn resolve(&self) -> Result<ResolvedRequest, DomainError> {
        let mut request = resolver::resolve(&self.located.definition, &self.context)?;

        // The invocation adds to what the file declares rather than replacing
        // it: see [`SendRequestInput::insecure_tls`].
        request.options.insecure_tls |= self.insecure_tls;

        Ok(request)
    }

    /// Gives a placeholder the value it reads from another request's response.
    pub(crate) fn supply(
        &mut self,
        placeholder: &str,
        exchange: &Exchange,
    ) -> Result<(), DomainError> {
        if let Some(reference) = ResponseReference::parse(placeholder)? {
            let value = escape_placeholders(&reference.read(exchange)?);
            self.context.push(
                VariableScope::new(format!("response:{}", exchange.request.id))
                    .with(placeholder, value),
            );
        }
        Ok(())
    }
}

/// The application service that resolves a request without running it.
pub struct RequestPreparer {
    collections: Arc<dyn CollectionRepository>,
    environments: Arc<dyn EnvironmentRepository>,
    secrets: Arc<dyn SecretProvider>,
    dynamic: Arc<dyn DynamicSource>,
}

impl RequestPreparer {
    /// Injects the ports it needs.
    #[must_use]
    pub fn new(
        collections: Arc<dyn CollectionRepository>,
        environments: Arc<dyn EnvironmentRepository>,
        secrets: Arc<dyn SecretProvider>,
        dynamic: Arc<dyn DynamicSource>,
    ) -> Self {
        Self {
            collections,
            environments,
            secrets,
            dynamic,
        }
    }

    /// Locates the request, assembles its variables and resolves it.
    ///
    /// # Errors
    ///
    /// - [`ApplicationError::RequestNotFound`] when the identifier does not
    ///   exist.
    /// - [`ApplicationError::EnvironmentNotFound`] when a non-existent
    ///   environment was asked for. Failing here is deliberate: running against
    ///   the wrong environment because of a typo is worse than not running.
    /// - [`ApplicationError::Domain`] when interpolation or the URL fails, which
    ///   includes reading the response of a request: nothing is sent from here,
    ///   so its value cannot be known.
    /// - [`ApplicationError::Repository`] when the workspace cannot be read.
    pub async fn prepare(
        &self,
        input: &SendRequestInput,
    ) -> Result<RequestPreparation, ApplicationError> {
        let draft = self.draft(input).await?;

        let request = match draft.resolve() {
            Ok(request) => request,
            Err(error) => {
                // "Only known once `lgoin` has run" would send the reader off
                // to run something that does not exist.
                if let DomainError::ResponseNeeded { request, .. } = &error {
                    self.sibling(draft.id(), request).await?;
                }
                return Err(error.into());
            }
        };

        Ok(RequestPreparation {
            request,
            context: draft.context,
            environment: draft.environment,
        })
    }

    /// Locates the request and assembles its variables, without resolving it.
    pub(crate) async fn draft(&self, input: &SendRequestInput) -> Result<Draft, ApplicationError> {
        let located = self.locate(input).await?;
        let environment = self
            .resolve_environment(input.environment.as_deref())
            .await?;
        let secrets = self.secrets.secrets().await?;

        let context = build_variable_context(
            &located,
            environment.as_ref(),
            secrets,
            input.overrides.clone(),
            // One seed per execution: every `{{$…}}` in the same request looks
            // at the same clock.
            self.dynamic.seed(),
        );

        Ok(Draft {
            located,
            context,
            environment,
            insecure_tls: input.insecure_tls,
        })
    }

    /// Finds the request called `name` in the same collection as `id`.
    ///
    /// The search stops at the file because that is where the rest of the
    /// ecosystem looks: a reference that only resolved across files here would
    /// be a workspace that no longer opens anywhere else.
    ///
    /// # Errors
    ///
    /// [`ApplicationError::RequestNotFound`] when there is none.
    pub(crate) async fn sibling(
        &self,
        id: &RequestId,
        name: &str,
    ) -> Result<RequestId, ApplicationError> {
        let collections = self.collections.list_collections().await?;

        collections
            .iter()
            .find(|collection| collection.requests.iter().any(|request| &request.id == id))
            .and_then(|collection| {
                collection
                    .requests
                    .iter()
                    .find(|request| request.name == name)
            })
            .map(|request| request.id.clone())
            .ok_or_else(|| ApplicationError::RequestNotFound {
                id: id.sibling(name).to_string(),
            })
    }

    /// Finds the request and turns "does not exist" into a use-case error.
    async fn locate(&self, input: &SendRequestInput) -> Result<LocatedRequest, ApplicationError> {
        self.collections
            .find_request(&input.request_id)
            .await?
            .ok_or_else(|| ApplicationError::RequestNotFound {
                id: input.request_id.to_string(),
            })
    }

    /// Resolves the requested environment; `None` when none was asked for.
    async fn resolve_environment(
        &self,
        name: Option<&str>,
    ) -> Result<Option<Environment>, ApplicationError> {
        let Some(name) = name else {
            return Ok(None);
        };

        self.environments
            .find_environment(name)
            .await?
            .ok_or_else(|| ApplicationError::EnvironmentNotFound {
                name: name.to_owned(),
            })
            .map(Some)
    }
}
