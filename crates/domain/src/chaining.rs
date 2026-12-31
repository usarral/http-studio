//! Reading one request's response from another: `{{login.response.body.$.token}}`.
//!
//! The syntax is VS Code REST Client's, which Visual Studio also adopted. It is
//! the one of the three in the ecosystem that needs no script: JetBrains stores
//! the value from JavaScript, and httpyac exposes the response as an object to
//! its own.
//!
//! The domain knows what such a placeholder *means* and how to read the value
//! out of an exchange. It does not know how to get that exchange: resolving one
//! with no value yet fails with [`DomainError::ResponseNeeded`], and the
//! application layer decides whether to run the request or just to say so.

use crate::error::DomainError;
use crate::json_path;
use crate::model::Exchange;

/// What separates the request's name from the part of its response.
const RESPONSE: &str = ".response.";

/// A placeholder that reads another request's response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseReference {
    /// The name of the request whose response is read.
    pub request: String,
    /// The placeholder's full contents, for messages.
    placeholder: String,
    /// What is read from the response.
    part: Part,
}

/// The part of a response a placeholder points at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    /// The whole body, as text (`body.*`).
    Body,
    /// One value of a JSON body (`body.$.token`).
    Json(Vec<String>),
    /// One header (`headers.Location`).
    Header(String),
}

impl ResponseReference {
    /// Reads a placeholder's contents.
    ///
    /// Returns `None` when it is not a reference to a response, in which case
    /// it is a variable like any other.
    ///
    /// # Errors
    ///
    /// [`DomainError::InvalidResponseReference`] when it does point at a
    /// response but at a part we cannot read.
    pub fn parse(placeholder: &str) -> Result<Option<Self>, DomainError> {
        let Some((request, part)) = placeholder.split_once(RESPONSE) else {
            return Ok(None);
        };

        let invalid = |reason: String| DomainError::InvalidResponseReference {
            placeholder: placeholder.to_owned(),
            reason,
        };

        let part = if let Some(header) = part.strip_prefix("headers.") {
            Part::Header(header.to_owned())
        } else if part == "body.*" {
            Part::Body
        } else if part.starts_with("body.//") {
            return Err(invalid("XPath is not supported, only JSON".to_owned()));
        } else if let Some(path) = part.strip_prefix("body.") {
            Part::Json(json_path::parse(path).map_err(invalid)?)
        } else {
            return Err(invalid(
                "expected `body.$.path`, `body.*` or `headers.Name`".to_owned(),
            ));
        };

        Ok(Some(Self {
            request: request.to_owned(),
            placeholder: placeholder.to_owned(),
            part,
        }))
    }

    /// Reads the value out of the exchange that answered.
    ///
    /// # Errors
    ///
    /// [`DomainError::InvalidResponseReference`] when the response does not
    /// hold it. A JSON `null` counts as not holding it: the alternative is an
    /// `Authorization: Bearer ` with nothing behind it, which fails later and
    /// somewhere else.
    pub fn read(&self, exchange: &Exchange) -> Result<String, DomainError> {
        self.value(exchange)
            .map_err(|reason| DomainError::InvalidResponseReference {
                placeholder: self.placeholder.clone(),
                reason,
            })
    }

    /// The implementation of [`ResponseReference::read`], with a bare reason.
    fn value(&self, exchange: &Exchange) -> Result<String, String> {
        match &self.part {
            Part::Body => Ok(exchange.body.as_text().into_owned()),
            Part::Header(name) => exchange
                .head
                .headers
                .iter()
                .find(|header| header.name.eq_ignore_ascii_case(name))
                .map(|header| header.value.clone())
                .ok_or_else(|| format!("the response has no `{name}` header")),
            Part::Json(path) => {
                let root: serde_json::Value = serde_json::from_str(exchange.body.as_text().trim())
                    .map_err(|error| format!("the response is not valid JSON: {error}"))?;

                match json_path::select(&root, path)? {
                    serde_json::Value::Null => Err("the value is null".to_owned()),
                    serde_json::Value::String(text) => Ok(text.clone()),
                    other => Ok(other.to_string()),
                }
            }
        }
    }
}

/// Escapes a text so interpolating it gives back exactly that text.
///
/// What a server answers is data. Without this, a response holding `{{token}}`
/// would have the variable expanded into whatever is sent next, and the server
/// would be choosing which of our values it gets to see.
#[must_use]
pub fn escape_placeholders(text: &str) -> String {
    text.replace("{{", "\\{{")
}

#[cfg(test)]
mod tests {
    // In tests, `unwrap` documents the expectation and its panic IS the failure.
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::model::{
        Body, Header, HttpMethod, RequestId, RequestOptions, ResolvedRequest, ResponseBody,
        ResponseHead, Timings,
    };
    use crate::variables::{VariableContext, VariableScope, interpolate};

    fn exchange(body: &str) -> Exchange {
        Exchange {
            request: ResolvedRequest {
                id: RequestId::new("auth/login"),
                method: HttpMethod::Post,
                url: "https://api.test/login".parse().unwrap(),
                headers: Vec::new(),
                body: Body::Empty,
                options: RequestOptions::default(),
            },
            head: ResponseHead {
                status: 200,
                version: "HTTP/1.1".to_owned(),
                headers: vec![Header::new("location", "/session/7")],
            },
            body: ResponseBody {
                bytes: body.as_bytes().to_vec(),
            },
            timings: Timings::default(),
        }
    }

    fn read(placeholder: &str, body: &str) -> Result<String, DomainError> {
        ResponseReference::parse(placeholder)?
            .unwrap()
            .read(&exchange(body))
    }

    #[test]
    fn reads_a_value_of_the_json_body() {
        let body = r#"{"token":"abc","user":{"ids":[7,8]}}"#;

        assert_eq!(read("login.response.body.$.token", body).unwrap(), "abc");
        assert_eq!(
            read("login.response.body.$.user.ids[1]", body).unwrap(),
            "8"
        );
    }

    #[test]
    fn reads_the_whole_body_and_a_header_whatever_its_case() {
        assert_eq!(read("login.response.body.*", "plain").unwrap(), "plain");
        assert_eq!(
            read("login.response.headers.Location", "").unwrap(),
            "/session/7"
        );
    }

    #[test]
    fn an_ordinary_variable_is_not_a_reference() {
        for name in ["token", "api.response", "$uuid"] {
            assert_eq!(ResponseReference::parse(name).unwrap(), None, "{name}");
        }
    }

    #[test]
    fn a_null_is_an_error_rather_than_an_empty_token() {
        let error = read("login.response.body.$.token", r#"{"token":null}"#).unwrap_err();

        assert!(error.to_string().contains("null"), "{error}");
    }

    #[test]
    fn a_part_we_cannot_read_says_which_ones_we_can() {
        for (placeholder, expected) in [
            ("login.response.status", "headers.Name"),
            ("login.response.body.token", "start with `$`"),
            ("login.response.body.//token", "XPath"),
        ] {
            let error = ResponseReference::parse(placeholder)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn a_response_cannot_make_us_expand_our_own_variables() {
        let hostile = r"a {{secret}} b \{{secret}}";
        let context = VariableContext::new().with_scope(
            VariableScope::new("test")
                .with("secret", "s3cr3t")
                .with("answer", escape_placeholders(hostile)),
        );

        assert_eq!(interpolate("{{answer}}", &context).unwrap(), hostile);
    }
}
