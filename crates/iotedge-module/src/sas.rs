//! Shared access signature tokens for the module identity.
//!
//! Format, as built by the Microsoft device SDKs and verified by edgeHub:
//!
//! ```text
//! sr  = url_encode("{hub}/devices/{url_encode(device)}/modules/{url_encode(module)}")
//! sig = base64(HMAC-SHA256(module key, "{sr}\n{expiry}"))      computed by the workload API
//! SharedAccessSignature sr={sr}&sig={url_encode(sig)}&se={expiry}
//! ```
//!
//! edgeHub verifies the signature over `sr` exactly as sent, so the encoded
//! form is signed. The audience is the IoT hub hostname even though the
//! connection goes to the local gateway.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::config::EdgeEnvironment;
use crate::workload::WorkloadClient;
use crate::{Error, Result};

/// Everything but RFC 3986 unreserved characters is encoded.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A signed token and the moment it stops being valid.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SasToken {
    pub(crate) value: String,
    pub(crate) expires_at: SystemTime,
}

impl std::fmt::Debug for SasToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the signature: logs are often shipped off the device.
        f.debug_struct("SasToken")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The resource URI the token grants access to, already encoded.
pub(crate) fn resource_uri(env: &EdgeEnvironment) -> String {
    let resource = format!(
        "{}/devices/{}/modules/{}",
        env.iothub_hostname,
        utf8_percent_encode(&env.device_id, COMPONENT),
        utf8_percent_encode(&env.module_id, COMPONENT),
    );
    utf8_percent_encode(&resource, COMPONENT).to_string()
}

/// Text the workload API signs.
pub(crate) fn string_to_sign(resource_uri: &str, expiry_unix_secs: u64) -> String {
    format!("{resource_uri}\n{expiry_unix_secs}")
}

/// Assembles the token from its parts.
pub(crate) fn format_token(
    resource_uri: &str,
    signature_base64: &str,
    expiry_unix_secs: u64,
) -> String {
    format!(
        "SharedAccessSignature sr={resource_uri}&sig={}&se={expiry_unix_secs}",
        utf8_percent_encode(signature_base64, COMPONENT)
    )
}

/// Issues a token valid for `ttl` from now, signed by the workload API.
pub(crate) async fn issue(
    env: &EdgeEnvironment,
    workload: &WorkloadClient,
    ttl: Duration,
) -> Result<SasToken> {
    let expires_at = SystemTime::now() + ttl;
    let expiry = expires_at
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Environment("system clock is before 1970".into()))?
        .as_secs();
    let resource = resource_uri(env);
    let signature = workload
        .sign(string_to_sign(&resource, expiry).as_bytes())
        .await?;
    Ok(SasToken {
        value: format_token(&resource, &signature, expiry),
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> EdgeEnvironment {
        EdgeEnvironment {
            iothub_hostname: "contoso.azure-devices.net".into(),
            gateway_hostname: "gw".into(),
            device_id: "line#4".into(),
            module_id: "machine-telemetry".into(),
            generation_id: "1".into(),
            workload_socket: "/tmp/x.sock".into(),
            workload_api_version: "2018-06-28".into(),
        }
    }

    #[test]
    fn resource_uri_is_encoded_twice_for_ids_and_once_for_the_whole() {
        // IoT Hub allows `#` in device ids. It is encoded inside the path (%23),
        // then the whole resource is encoded again (%2523), as the C# SDK does.
        assert_eq!(
            resource_uri(&env()),
            "contoso.azure-devices.net%2Fdevices%2Fline%25234%2Fmodules%2Fmachine-telemetry"
        );
    }

    #[test]
    fn token_layout_matches_the_service_format() {
        let resource = resource_uri(&env());
        assert_eq!(
            string_to_sign(&resource, 1_700_000_000),
            format!("{resource}\n1700000000")
        );
        assert_eq!(
            format_token("sr", "ab+/c=", 1_700_000_000),
            "SharedAccessSignature sr=sr&sig=ab%2B%2Fc%3D&se=1700000000"
        );
    }

    #[test]
    fn debug_output_hides_the_signature() {
        let token = SasToken {
            value: "SharedAccessSignature sig=secret".into(),
            expires_at: UNIX_EPOCH,
        };
        assert!(!format!("{token:?}").contains("secret"));
    }
}
