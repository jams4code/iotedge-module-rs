//! Direct method calls from this module to another module or device, through edgeHub.
//!
//! edgeHub exposes them over HTTPS on port 443, not over MQTT:
//!
//! ```text
//! POST https://{gateway}:443/twins/{device}/modules/{module}/methods?api-version=2020-09-30
//! Authorization: SharedAccessSignature ...     (this module's token)
//! x-ms-edge-moduleId: {this device}/{this module}
//! {"methodName": "...", "payload": ..., "responseTimeoutInSeconds": n, "connectTimeoutInSeconds": n}
//! ```
//!
//! edgeHub only accepts the call from a module on the same device.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpStream;

use crate::config::EdgeEnvironment;
use crate::method::{MethodInvocation, MethodResult};
use crate::workload::WorkloadClient;
use crate::{Error, Result, sas, tls};

const API_VERSION: &str = "2020-09-30";
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
/// Extra time on top of edgeHub's own timeouts before the client gives up.
const MARGIN: Duration = Duration::from_secs(10);
/// edgeHub's response timeout when the request does not set one.
const EDGEHUB_DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// Tokens for single HTTP calls are short-lived.
const TOKEN_TTL: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub(crate) struct Invoker {
    pub(crate) env: Arc<EdgeEnvironment>,
    pub(crate) workload: WorkloadClient,
    pub(crate) port: u16,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Body<'a> {
    method_name: &'a str,
    payload: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_timeout_in_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connect_timeout_in_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct Answer {
    status: i32,
    #[serde(default)]
    payload: Value,
}

#[derive(Deserialize)]
struct Failure {
    message: String,
}

impl Invoker {
    pub(crate) async fn invoke(
        &self,
        device_id: &str,
        module_id: Option<&str>,
        invocation: &MethodInvocation,
    ) -> Result<MethodResult> {
        let limit = invocation
            .response_timeout
            .unwrap_or(EDGEHUB_DEFAULT_RESPONSE_TIMEOUT)
            + invocation.connect_timeout.unwrap_or_default()
            + MARGIN;
        tokio::time::timeout(limit, self.call(device_id, module_id, invocation))
            .await
            .unwrap_or(Err(Error::Timeout {
                operation: "method invocation",
                after: limit,
            }))
    }

    async fn call(
        &self,
        device_id: &str,
        module_id: Option<&str>,
        invocation: &MethodInvocation,
    ) -> Result<MethodResult> {
        let env = &self.env;
        let mut path = format!("/twins/{}", utf8_percent_encode(device_id, PATH_SEGMENT));
        if let Some(module_id) = module_id {
            path.push_str("/modules/");
            path.extend(utf8_percent_encode(module_id, PATH_SEGMENT));
        }
        path.push_str("/methods?api-version=");
        path.push_str(API_VERSION);

        let body = serde_json::to_vec(&Body {
            method_name: &invocation.method_name,
            payload: &invocation.payload,
            response_timeout_in_seconds: invocation.response_timeout.map(|t| t.as_secs()),
            connect_timeout_in_seconds: invocation.connect_timeout.map(|t| t.as_secs()),
        })?;

        let config = tls::client_config(&self.workload.trust_bundle().await?)?;
        let token = sas::issue(env, &self.workload, TOKEN_TTL).await?;
        let host = env.gateway_hostname.as_str();
        let endpoint = format!("{host}:{}", self.port);
        let tcp = TcpStream::connect((host, self.port))
            .await
            .map_err(|source| Error::Connect {
                endpoint: endpoint.clone(),
                source,
            })?;
        let stream = tokio_rustls::TlsConnector::from(config)
            .connect(tls::server_name(host)?, tcp)
            .await
            .map_err(|error| Error::Tls(format!("handshake with {endpoint} failed: {error}")))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| {
                Error::Protocol(format!("HTTP handshake with {endpoint} failed: {error}"))
            })?;
        let driver = tokio::spawn(connection);

        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::HOST, host)
            .header(header::AUTHORIZATION, token.value)
            .header(
                "x-ms-edge-moduleId",
                format!("{}/{}", env.device_id, env.module_id),
            )
            .header(header::USER_AGENT, crate::USER_AGENT)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Full::new(Bytes::from(body)))
            .map_err(|error| Error::Protocol(format!("invalid method request: {error}")))?;
        let result = async {
            let response = sender.send_request(request).await?;
            let status = response.status();
            let bytes = response.into_body().collect().await?.to_bytes();
            Ok::<_, hyper::Error>((status, bytes))
        }
        .await;
        driver.abort();
        let (status, bytes) = result.map_err(|error| {
            Error::Protocol(format!("method request to {endpoint} failed: {error}"))
        })?;

        if status == StatusCode::OK {
            let answer: Answer = serde_json::from_slice(&bytes)?;
            return Ok(MethodResult {
                status: answer.status,
                payload: answer.payload,
            });
        }
        let message = serde_json::from_slice::<Failure>(&bytes).map_or_else(
            |_| String::from_utf8_lossy(&bytes).into_owned(),
            |failure| failure.message,
        );
        Err(Error::Invocation {
            status: status.as_u16(),
            message,
        })
    }
}
