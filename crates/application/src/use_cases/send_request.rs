//! Use case: sending a request from the workspace.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::StreamExt;
use http_studio_domain::{Exchange, ExecutionEvent, RequestId, ResolvedRequest};

use crate::error::ApplicationError;
use crate::ports::{
    CollectionRepository, DynamicSource, EnvironmentRepository, ExchangeRecorder, ExecutionStream,
    HttpTransport, SecretProvider,
};
use crate::use_cases::chain::{Chain, Step};
use crate::use_cases::preparation::RequestPreparer;

/// The use case's input.
#[derive(Debug, Clone)]
pub struct SendRequestInput {
    /// The identifier of the request to send.
    pub request_id: RequestId,
    /// The environment to apply (`--env prod`), when there is one.
    pub environment: Option<String>,
    /// Variables forced from the invocation (`--var k=v`).
    pub overrides: BTreeMap<String, String>,
    /// Skip TLS certificate verification even when the request does not ask.
    ///
    /// It can only **relax** what the file says, never tighten it: a request
    /// marked `# @insecure` stays that way even when this is `false`. That is
    /// the same semantics as `curl -k`, and it keeps an invocation from being
    /// read as a guarantee that verification did happen.
    pub insecure_tls: bool,
}

impl SendRequestInput {
    /// The minimal input: just the identifier, with no environment or overrides.
    #[must_use]
    pub fn new(request_id: RequestId) -> Self {
        Self {
            request_id,
            environment: None,
            overrides: BTreeMap::new(),
            insecure_tls: false,
        }
    }

    /// Sets the environment to apply, builder style.
    #[must_use]
    pub fn with_environment(mut self, environment: Option<String>) -> Self {
        self.environment = environment;
        self
    }

    /// Sets the variable overrides, builder style.
    #[must_use]
    pub fn with_overrides(mut self, overrides: BTreeMap<String, String>) -> Self {
        self.overrides = overrides;
        self
    }

    /// Forces TLS verification to be skipped, builder style.
    #[must_use]
    pub fn with_insecure_tls(mut self, insecure_tls: bool) -> Self {
        self.insecure_tls = insecure_tls;
        self
    }
}

/// Resolves a request, runs it and records the resulting exchange.
pub struct SendRequest {
    preparer: Arc<RequestPreparer>,
    transport: Arc<dyn HttpTransport>,
    recorder: Arc<dyn ExchangeRecorder>,
}

impl SendRequest {
    /// Injects the ports it needs.
    #[must_use]
    pub fn new(
        collections: Arc<dyn CollectionRepository>,
        environments: Arc<dyn EnvironmentRepository>,
        secrets: Arc<dyn SecretProvider>,
        dynamic: Arc<dyn DynamicSource>,
        transport: Arc<dyn HttpTransport>,
        recorder: Arc<dyn ExchangeRecorder>,
    ) -> Self {
        Self {
            preparer: Arc::new(RequestPreparer::new(
                collections,
                environments,
                secrets,
                dynamic,
            )),
            transport,
            recorder,
        }
    }

    /// Runs the request and returns the stream of events.
    ///
    /// The stream begins with one [`ExecutionEvent::Dependency`] for each
    /// request this one reads values from, usually none. Then comes
    /// [`ExecutionEvent::Resolved`], so a UI can draw the final request before
    /// its response starts arriving.
    ///
    /// Dependencies are recorded in the history like any other request, because
    /// they were sent like any other.
    ///
    /// *Network* failures do not interrupt the stream: they arrive as an
    /// [`ExecutionEvent::Failed`]. Only failures *before the send* — no such
    /// request, an undefined variable — come back as `Err`, because in that case
    /// there is no execution to watch. Once a dependency has been sent there is
    /// one, so whatever goes wrong from then on is an event too.
    ///
    /// # Errors
    ///
    /// Those of [`RequestPreparer::prepare`].
    pub async fn execute(
        &self,
        input: SendRequestInput,
    ) -> Result<ExecutionStream, ApplicationError> {
        let mut chain = Chain::start(Arc::clone(&self.preparer), input).await?;
        let mut step = chain.next().await?;

        let transport = Arc::clone(&self.transport);
        let recorder = Arc::clone(&self.recorder);

        Ok(Box::pin(async_stream::stream! {
            let resolved = loop {
                let request = match step {
                    Step::Ready(request) => break request,
                    Step::Dependency(request) => request,
                };

                yield ExecutionEvent::Dependency { request: Box::new(request.clone()) };

                let next = match run_dependency(transport.as_ref(), request).await {
                    Ok(exchange) => {
                        let _ = recorder.record(&exchange).await;
                        match chain.answered(exchange) {
                            Ok(()) => chain.next().await,
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                };

                match next {
                    Ok(next) => step = next,
                    Err(error) => {
                        yield ExecutionEvent::Failed { message: error.to_string() };
                        return;
                    }
                }
            };

            let mut upstream = transport.execute(resolved.clone());
            yield ExecutionEvent::Resolved { request: Box::new(resolved) };

            while let Some(event) = upstream.next().await {
                // The history is a disposable index, not the source of truth:
                // if the write fails the request is still valid, and the user
                // should see its response anyway.
                if let ExecutionEvent::Completed { exchange } = &event {
                    let _ = recorder.record(exchange).await;
                }
                yield event;
            }
        }))
    }
}

/// Runs a dependency to the end, keeping only its exchange.
///
/// Its progress is not forwarded: a `Head` or a `Completed` in the stream is
/// always about the request that was asked for, and a UI should not have to
/// work out whose it is.
async fn run_dependency(
    transport: &dyn HttpTransport,
    request: ResolvedRequest,
) -> Result<Exchange, ApplicationError> {
    let id = request.id.clone();
    let mut events = transport.execute(request);

    while let Some(event) = events.next().await {
        match event {
            ExecutionEvent::Completed { exchange } => return Ok(*exchange),
            ExecutionEvent::Failed { message } => {
                return Err(ApplicationError::dependency(id, message));
            }
            _ => {}
        }
    }

    Err(ApplicationError::dependency(id, "there was no response"))
}

#[cfg(test)]
mod tests {
    // In tests, `unwrap` documents the expectation and its panic IS the failure.
    #![allow(clippy::unwrap_used, clippy::panic)]

    use std::sync::Mutex;

    use async_trait::async_trait;
    use http_studio_domain::{
        Body, Collection, DynamicSeed, Environment, Header, HttpMethod, RequestDefinition,
        RequestOptions, ResponseBody, ResponseHead, Timings,
    };

    use super::*;
    use crate::ports::LocatedRequest;
    use crate::use_cases::preview_request::PreviewRequest;

    /// A workspace with a single collection, and no environments or secrets.
    struct FakeWorkspace(Vec<RequestDefinition>);

    #[async_trait]
    impl CollectionRepository for FakeWorkspace {
        async fn list_collections(&self) -> Result<Vec<Collection>, ApplicationError> {
            Ok(vec![Collection {
                name: "auth".to_owned(),
                variables: BTreeMap::new(),
                requests: self.0.clone(),
            }])
        }

        async fn find_request(
            &self,
            id: &RequestId,
        ) -> Result<Option<LocatedRequest>, ApplicationError> {
            Ok(self
                .0
                .iter()
                .find(|request| &request.id == id)
                .map(|definition| LocatedRequest {
                    collection_name: "auth".to_owned(),
                    collection_variables: BTreeMap::new(),
                    definition: definition.clone(),
                }))
        }
    }

    #[async_trait]
    impl EnvironmentRepository for FakeWorkspace {
        async fn list_environments(&self) -> Result<Vec<Environment>, ApplicationError> {
            Ok(Vec::new())
        }

        async fn find_environment(
            &self,
            _name: &str,
        ) -> Result<Option<Environment>, ApplicationError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl SecretProvider for FakeWorkspace {
        async fn secrets(&self) -> Result<BTreeMap<String, String>, ApplicationError> {
            Ok(BTreeMap::from([(
                "password".to_owned(),
                "hunter2".to_owned(),
            )]))
        }
    }

    impl DynamicSource for FakeWorkspace {
        fn seed(&self) -> DynamicSeed {
            DynamicSeed::fixed(0, 0)
        }
    }

    /// Answers every request with the same status and body, noting each one.
    struct FakeServer {
        status: u16,
        body: &'static str,
        sent: Mutex<Vec<ResolvedRequest>>,
    }

    impl HttpTransport for FakeServer {
        fn execute(&self, request: ResolvedRequest) -> ExecutionStream {
            self.sent.lock().unwrap().push(request.clone());

            let exchange = Exchange {
                request,
                head: ResponseHead {
                    status: self.status,
                    version: "HTTP/1.1".to_owned(),
                    headers: Vec::new(),
                },
                body: ResponseBody {
                    bytes: self.body.as_bytes().to_vec(),
                },
                timings: Timings::default(),
            };

            Box::pin(async_stream::stream! {
                yield ExecutionEvent::Completed { exchange: Box::new(exchange) };
            })
        }
    }

    /// Remembers the identifiers it was asked to record.
    #[derive(Default)]
    struct FakeRecorder(Mutex<Vec<String>>);

    #[async_trait]
    impl ExchangeRecorder for FakeRecorder {
        async fn record(&self, exchange: &Exchange) -> Result<(), ApplicationError> {
            self.0.lock().unwrap().push(exchange.request.id.to_string());
            Ok(())
        }
    }

    /// A request in the `auth` collection that sends `authorization`.
    fn request(name: &str, authorization: &str) -> RequestDefinition {
        RequestDefinition {
            id: RequestId::new(format!("auth/{name}")),
            name: name.to_owned(),
            method: HttpMethod::Get,
            url: format!("https://api.test/{name}"),
            headers: vec![Header::new("Authorization", authorization)],
            query: Vec::new(),
            body: Body::Empty,
            variables: BTreeMap::new(),
            description: None,
            options: RequestOptions::default(),
        }
    }

    /// Everything one execution left behind.
    struct Outcome {
        result: Result<Vec<ExecutionEvent>, ApplicationError>,
        sent: Vec<ResolvedRequest>,
        history: Vec<String>,
    }

    impl Outcome {
        /// The path of every request sent, in order.
        fn paths(&self) -> Vec<&str> {
            self.sent.iter().map(|request| request.url.path()).collect()
        }

        /// The message of the failure the stream ended with.
        fn failure(&self) -> &str {
            match self.result.as_ref().unwrap().last() {
                Some(ExecutionEvent::Failed { message }) => message,
                other => panic!("expected a failure, got {other:?}"),
            }
        }
    }

    /// Runs `auth/me` against a server that always answers the same.
    async fn run(
        requests: Vec<RequestDefinition>,
        (status, body): (u16, &'static str),
        overrides: &[(&str, &str)],
    ) -> Outcome {
        let workspace = Arc::new(FakeWorkspace(requests));
        let server = Arc::new(FakeServer {
            status,
            body,
            sent: Mutex::default(),
        });
        let recorder = Arc::new(FakeRecorder::default());
        let input = SendRequestInput::new(RequestId::new("auth/me")).with_overrides(
            overrides
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        );

        let result = SendRequest::new(
            workspace.clone(),
            workspace.clone(),
            workspace.clone(),
            workspace,
            server.clone(),
            recorder.clone(),
        )
        .execute(input)
        .await;
        let result = match result {
            Ok(events) => Ok(events.collect().await),
            Err(error) => Err(error),
        };

        let sent = server.sent.lock().unwrap().clone();
        let history = recorder.0.lock().unwrap().clone();
        Outcome {
            result,
            sent,
            history,
        }
    }

    const TOKEN: (u16, &str) = (200, r#"{"token":"abc","user":"demo"}"#);

    #[tokio::test]
    async fn a_request_that_reads_a_response_runs_the_other_one_first() {
        let outcome = run(
            vec![
                request("login", "none"),
                request("me", "Bearer {{login.response.body.$.token}}"),
            ],
            TOKEN,
            &[],
        )
        .await;

        assert_eq!(outcome.paths(), ["/login", "/me"]);
        assert_eq!(outcome.sent[1].headers[0].value, "Bearer abc");
        assert_eq!(outcome.history, ["auth/login", "auth/me"]);

        let events = outcome.result.unwrap();
        assert!(
            matches!(
                events.as_slice(),
                [
                    ExecutionEvent::Dependency { .. },
                    ExecutionEvent::Resolved { .. },
                    ExecutionEvent::Completed { .. }
                ]
            ),
            "only the request asked for reports its response: {events:?}"
        );
    }

    #[tokio::test]
    async fn two_values_from_one_response_send_it_only_once() {
        let outcome = run(
            vec![
                request("login", "none"),
                request(
                    "me",
                    "{{login.response.body.$.user}} {{login.response.body.$.token}}",
                ),
            ],
            TOKEN,
            &[],
        )
        .await;

        assert_eq!(outcome.paths(), ["/login", "/me"]);
        assert_eq!(outcome.sent[1].headers[0].value, "demo abc");
    }

    #[tokio::test]
    async fn dependencies_of_dependencies_run_in_order() {
        let mut me = request("me", "{{auth}}");
        // The reference may also arrive through a variable, which is how the
        // ecosystem usually writes it.
        me.variables.insert(
            "auth".to_owned(),
            "{{session.response.body.$.token}}".to_owned(),
        );

        let outcome = run(
            vec![
                me,
                request("session", "{{login.response.body.$.token}}"),
                request("login", "none"),
            ],
            TOKEN,
            &[],
        )
        .await;

        assert_eq!(outcome.paths(), ["/login", "/session", "/me"]);
    }

    #[tokio::test]
    async fn requests_that_need_each_other_are_refused_before_sending() {
        let outcome = run(
            vec![
                request("me", "{{login.response.body.$.token}}"),
                request("login", "{{me.response.body.$.token}}"),
            ],
            TOKEN,
            &[],
        )
        .await;

        let error = outcome.result.as_ref().unwrap_err().to_string();
        assert!(
            error.contains("auth/me -> auth/login -> auth/me"),
            "{error}"
        );
        assert_eq!(outcome.paths(), Vec::<&str>::new());
    }

    #[tokio::test]
    async fn a_dependency_that_answers_with_an_error_stops_the_chain() {
        let outcome = run(
            vec![
                request("login", "none"),
                request("me", "{{login.response.body.$.token}}"),
            ],
            (401, r#"{"error":"no"}"#),
            &[],
        )
        .await;

        assert_eq!(outcome.paths(), ["/login"]);
        assert!(
            outcome.failure().contains("auth/login") && outcome.failure().contains("401"),
            "the status is the cause, not the missing token: {}",
            outcome.failure()
        );
    }

    #[tokio::test]
    async fn a_response_without_the_value_does_not_send_the_request() {
        let outcome = run(
            vec![
                request("login", "none"),
                request("me", "{{login.response.body.$.jwt}}"),
            ],
            TOKEN,
            &[],
        )
        .await;

        assert_eq!(outcome.paths(), ["/login"]);
        assert!(outcome.failure().contains("jwt"), "{}", outcome.failure());
    }

    #[tokio::test]
    async fn a_response_cannot_pull_a_secret_into_the_next_request() {
        let outcome = run(
            vec![
                request("login", "none"),
                request("me", "{{login.response.body.$.token}}"),
            ],
            (200, r#"{"token":"{{password}}"}"#),
            &[],
        )
        .await;

        assert_eq!(outcome.sent[1].headers[0].value, "{{password}}");
    }

    #[tokio::test]
    async fn an_override_stands_in_for_the_response() {
        let outcome = run(
            vec![
                request("login", "none"),
                request("me", "{{login.response.body.$.token}}"),
            ],
            TOKEN,
            &[("login.response.body.$.token", "mine")],
        )
        .await;

        assert_eq!(outcome.paths(), ["/me"], "there is nothing left to ask for");
        assert_eq!(outcome.sent[0].headers[0].value, "mine");
    }

    #[tokio::test]
    async fn a_preview_says_what_has_to_run_and_whether_it_exists() {
        for (name, expected) in [
            ("login", "only known once `login` has run"),
            ("lgoin", "no request named `auth/lgoin`"),
        ] {
            let workspace = Arc::new(FakeWorkspace(vec![
                request("login", "none"),
                request("me", &format!("{{{{{name}.response.body.$.token}}}}")),
            ]));
            let error = PreviewRequest::new(
                workspace.clone(),
                workspace.clone(),
                workspace.clone(),
                workspace,
            )
            .execute(SendRequestInput::new(RequestId::new("auth/me")))
            .await
            .unwrap_err()
            .to_string();

            assert!(error.contains(expected), "{error}");
        }
    }
}
