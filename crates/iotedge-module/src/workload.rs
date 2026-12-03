//! Client for the IoT Edge workload API.
//!
//! The workload API is HTTP/1.1 on a Unix socket that the runtime mounts into
//! each module container. A module uses two operations:
//!
//! - `POST /modules/{module}/genid/{generation}/sign` signs data with the
//!   module's key, which never leaves the identity service.
//! - `GET /trust-bundle` returns the CA certificates that issued edgeHub's
//!   server certificate.
//!
//! The runtime checks that the caller's process belongs to the container of
//! the module named in the path, so a module can only sign for itself.

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;

use crate::config::EdgeEnvironment;
use crate::{Error, Result};

/// Characters kept as is in a path segment: RFC 3986 unreserved.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The workload socket serves at most 10 concurrent requests per module and
/// closes extra connections without a reply, so a closed connection is
/// retried like a server error.
const ATTEMPTS: u32 = 3;
const FIRST_RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Debug, Clone)]
pub(crate) struct WorkloadClient {
    socket: PathBuf,
    api_version: String,
    sign_path: String,
    timeout: Duration,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignRequest<'a> {
    key_id: &'a str,
    algo: &'a str,
    data: String,
}

#[derive(Deserialize)]
struct SignResponse {
    digest: String,
}

#[derive(Deserialize)]
struct TrustBundleResponse {
    certificate: String,
}

#[derive(Deserialize)]
struct ErrorResponse {
    message: String,
}

impl WorkloadClient {
    pub(crate) fn new(env: &EdgeEnvironment, timeout: Duration) -> Self {
        Self {
            socket: env.workload_socket.clone(),
            api_version: env.workload_api_version.clone(),
            sign_path: format!(
                "/modules/{}/genid/{}/sign",
                utf8_percent_encode(&env.module_id, PATH_SEGMENT),
                utf8_percent_encode(&env.generation_id, PATH_SEGMENT),
            ),
            timeout,
        }
    }

    /// Signs `data` with HMAC-SHA256 and the module's primary key. Returns the
    /// base64 digest.
    pub(crate) async fn sign(&self, data: &[u8]) -> Result<String> {
        let body = serde_json::to_vec(&SignRequest {
            key_id: "primary",
            algo: "HMACSHA256",
            data: BASE64.encode(data),
        })?;
        let response: SignResponse = self
            .call("sign", Method::POST, &self.sign_path, Some(body.into()))
            .await?;
        // Validate here so a malformed digest is reported as a workload error,
        // not later as an authentication failure at edgeHub.
        BASE64
            .decode(&response.digest)
            .map_err(|_| Error::Workload {
                operation: "sign",
                reason: "digest is not base64".into(),
            })?;
        Ok(response.digest)
    }

    /// Returns the PEM chain edgeHub's server certificate must chain to.
    pub(crate) async fn trust_bundle(&self) -> Result<String> {
        let response: TrustBundleResponse = self
            .call("trust-bundle", Method::GET, "/trust-bundle", None)
            .await?;
        Ok(response.certificate)
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        operation: &'static str,
        method: Method,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<T> {
        let uri = format!("{path}?api-version={}", self.api_version);
        let mut delay = FIRST_RETRY_DELAY;
        let mut attempt = 1;
        loop {
            let outcome =
                tokio::time::timeout(self.timeout, self.send(method.clone(), &uri, body.clone()))
                    .await
                    .unwrap_or_else(|_| {
                        Err(Failure::Transient(format!(
                            "no answer within {:?}",
                            self.timeout
                        )))
                    });
            match outcome {
                Ok((status, bytes)) if status.is_success() => {
                    return serde_json::from_slice(&bytes).map_err(|error| Error::Workload {
                        operation,
                        reason: format!("unexpected response body: {error}"),
                    });
                }
                Ok((status, bytes)) if status.is_server_error() && attempt < ATTEMPTS => {
                    tracing::debug!(operation, %status, attempt, "workload API server error, retrying");
                    drop(bytes);
                }
                Ok((status, bytes)) => return Err(self.status_error(operation, status, &bytes)),
                Err(Failure::Transient(reason)) if attempt < ATTEMPTS => {
                    tracing::debug!(operation, attempt, %reason, "workload API unavailable, retrying");
                }
                Err(Failure::Transient(reason) | Failure::Fatal(reason)) => {
                    return Err(Error::Workload { operation, reason });
                }
            }
            tokio::time::sleep(delay).await;
            delay *= 2;
            attempt += 1;
        }
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        body: Option<Bytes>,
    ) -> Result<(StatusCode, Bytes), Failure> {
        let stream = UnixStream::connect(&self.socket).await.map_err(|error| {
            let reason = format!(
                "cannot connect to {}: {error}; check that the module runs under IoT Edge and that \
                 the workload socket is mounted",
                self.socket.display()
            );
            if error.kind() == std::io::ErrorKind::NotFound {
                Failure::Fatal(reason)
            } else {
                Failure::Transient(reason)
            }
        })?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| Failure::Transient(format!("HTTP handshake failed: {error}")))?;
        let driver = tokio::spawn(connection);

        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::USER_AGENT, crate::USER_AGENT);
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let request = request
            .body(Full::new(body.unwrap_or_default()))
            .map_err(|error| Failure::Fatal(format!("invalid request: {error}")))?;

        let result = async {
            let response = sender.send_request(request).await?;
            let status = response.status();
            let bytes = response.into_body().collect().await?.to_bytes();
            Ok::<_, hyper::Error>((status, bytes))
        }
        .await
        .map_err(|error| Failure::Transient(format!("request failed: {error}")));
        driver.abort();
        result
    }

    fn status_error(&self, operation: &'static str, status: StatusCode, body: &[u8]) -> Error {
        let detail = serde_json::from_slice::<ErrorResponse>(body).map_or_else(
            |_| String::from_utf8_lossy(body).into_owned(),
            |error| error.message,
        );
        let hint = match status {
            StatusCode::FORBIDDEN => {
                "; the workload API only signs for the module whose container makes the call"
            }
            StatusCode::NOT_FOUND => {
                "; the module identity or generation is unknown to the runtime"
            }
            _ => "",
        };
        Error::Workload {
            operation,
            reason: format!(
                "HTTP {status} from {}: {detail}{hint}",
                self.socket.display()
            ),
        }
    }
}

enum Failure {
    Transient(String),
    Fatal(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FakeWorkload;

    #[tokio::test]
    async fn signs_through_the_socket() {
        let workload = FakeWorkload::start(b"module-key".to_vec(), "PEM".into());
        let client = WorkloadClient::new(&workload.environment("gw"), Duration::from_secs(2));
        let digest = client.sign(b"string-to-sign").await.unwrap();
        assert_eq!(
            digest,
            FakeWorkload::expected_digest(b"module-key", b"string-to-sign")
        );
        let request = workload.requests().pop().unwrap();
        assert_eq!(
            request.path,
            "/modules/machine-telemetry/genid/1234/sign?api-version=2022-08-03"
        );
    }

    #[tokio::test]
    async fn reads_the_trust_bundle() {
        let workload = FakeWorkload::start(b"k".to_vec(), "-----BEGIN CERTIFICATE-----".into());
        let client = WorkloadClient::new(&workload.environment("gw"), Duration::from_secs(2));
        assert_eq!(
            client.trust_bundle().await.unwrap(),
            "-----BEGIN CERTIFICATE-----"
        );
    }

    #[tokio::test]
    async fn forbidden_explains_the_cause() {
        let workload = FakeWorkload::start(b"k".to_vec(), String::new());
        workload.fail_next(403, 1);
        let client = WorkloadClient::new(&workload.environment("gw"), Duration::from_secs(2));
        let error = client.sign(b"x").await.unwrap_err().to_string();
        assert!(
            error.contains("403") && error.contains("only signs for the module"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn server_errors_are_retried() {
        let workload = FakeWorkload::start(b"k".to_vec(), String::new());
        workload.fail_next(500, 2);
        let client = WorkloadClient::new(&workload.environment("gw"), Duration::from_secs(5));
        assert!(client.sign(b"x").await.is_ok());
        assert_eq!(workload.requests().len(), 3);
    }

    #[tokio::test]
    async fn missing_socket_fails_fast_with_a_hint() {
        let mut env = FakeWorkload::detached_environment("gw");
        env.workload_socket = "/nonexistent/workload.sock".into();
        let client = WorkloadClient::new(&env, Duration::from_secs(2));
        let error = client.trust_bundle().await.unwrap_err().to_string();
        assert!(error.contains("runs under IoT Edge"), "{error}");
    }
}
