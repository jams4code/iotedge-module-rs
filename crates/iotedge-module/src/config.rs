//! Module configuration injected by the IoT Edge runtime.
//!
//! edgeAgent starts every module container with `IOTEDGE_*` environment
//! variables that name the module's identity, its hub, the local gateway and
//! the workload socket. A module needs nothing else to authenticate: no
//! connection string and no key.

use std::path::PathBuf;

use crate::{Error, Result};

/// Workload API version used when the runtime does not provide one. The
/// workload API accepts this version and every later one for signing and
/// trust-bundle requests.
const DEFAULT_WORKLOAD_API_VERSION: &str = "2018-06-28";

/// Identity and endpoints of the running module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeEnvironment {
    /// IoT hub hostname, such as `contoso.azure-devices.net`.
    pub iothub_hostname: String,
    /// Hostname of the edge device; resolves to edgeHub on the module network.
    pub gateway_hostname: String,
    /// Device identity of the edge device.
    pub device_id: String,
    /// Module identity of this module.
    pub module_id: String,
    /// Generation of the module identity, changed by IoT Hub when the module is recreated.
    pub generation_id: String,
    /// Path of the workload API Unix socket inside the container.
    pub workload_socket: PathBuf,
    /// Workload API version to request.
    pub workload_api_version: String,
}

impl EdgeEnvironment {
    /// Reads the environment edgeAgent injects into module containers.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads the configuration through `lookup`, which returns a variable's value.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let required =
            |name: &'static str| {
                lookup(name).filter(|value| !value.trim().is_empty()).ok_or_else(|| {
                Error::Environment(format!(
                    "{name} is not set; the module must be started by IoT Edge (edgeAgent sets \
                     IOTEDGE_* variables), or set it explicitly when running outside the runtime"
                ))
            })
            };

        let auth_scheme = required("IOTEDGE_AUTHSCHEME")?;
        if !auth_scheme.eq_ignore_ascii_case("sasToken") {
            return Err(Error::Environment(format!(
                "IOTEDGE_AUTHSCHEME is {auth_scheme:?}; only sasToken is supported"
            )));
        }

        let workload_uri = required("IOTEDGE_WORKLOADURI")?;
        let workload_socket = workload_uri
            .strip_prefix("unix://")
            .map(PathBuf::from)
            .ok_or_else(|| {
                Error::Environment(format!(
                    "IOTEDGE_WORKLOADURI is {workload_uri:?}; IoT Edge 1.2 and later expose the \
                     workload API on a Unix socket (unix:///var/run/iotedge/workload.sock)"
                ))
            })?;

        Ok(Self {
            iothub_hostname: required("IOTEDGE_IOTHUBHOSTNAME")?,
            gateway_hostname: required("IOTEDGE_GATEWAYHOSTNAME")?,
            device_id: required("IOTEDGE_DEVICEID")?,
            module_id: required("IOTEDGE_MODULEID")?,
            generation_id: required("IOTEDGE_MODULEGENERATIONID")?,
            workload_socket,
            workload_api_version: lookup("IOTEDGE_APIVERSION")
                .filter(|version| !version.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_WORKLOAD_API_VERSION.to_owned()),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn runtime_env() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("IOTEDGE_AUTHSCHEME", "sasToken"),
            (
                "IOTEDGE_WORKLOADURI",
                "unix:///var/run/iotedge/workload.sock",
            ),
            ("IOTEDGE_IOTHUBHOSTNAME", "contoso.azure-devices.net"),
            ("IOTEDGE_GATEWAYHOSTNAME", "gateway01"),
            ("IOTEDGE_DEVICEID", "gateway01"),
            ("IOTEDGE_MODULEID", "machine-telemetry"),
            ("IOTEDGE_MODULEGENERATIONID", "638700000000000000"),
            ("IOTEDGE_APIVERSION", "2022-08-03"),
        ])
    }

    fn read(vars: &HashMap<&str, &str>) -> Result<EdgeEnvironment> {
        EdgeEnvironment::from_lookup(|name| vars.get(name).map(|value| (*value).to_owned()))
    }

    #[test]
    fn reads_the_runtime_variables() {
        let env = read(&runtime_env()).unwrap();
        assert_eq!(
            env.workload_socket,
            PathBuf::from("/var/run/iotedge/workload.sock")
        );
        assert_eq!(env.module_id, "machine-telemetry");
        assert_eq!(env.workload_api_version, "2022-08-03");
    }

    #[test]
    fn defaults_the_workload_api_version() {
        let mut vars = runtime_env();
        vars.remove("IOTEDGE_APIVERSION");
        assert_eq!(
            read(&vars).unwrap().workload_api_version,
            DEFAULT_WORKLOAD_API_VERSION
        );
    }

    #[test]
    fn missing_variable_names_itself() {
        let mut vars = runtime_env();
        vars.remove("IOTEDGE_MODULEGENERATIONID");
        let message = read(&vars).unwrap_err().to_string();
        assert!(message.contains("IOTEDGE_MODULEGENERATIONID"), "{message}");
    }

    #[test]
    fn rejects_a_tcp_workload_uri() {
        let mut vars = runtime_env();
        vars.insert("IOTEDGE_WORKLOADURI", "http://10.0.0.1:15581");
        assert!(read(&vars).unwrap_err().to_string().contains("Unix socket"));
    }

    #[test]
    fn rejects_other_auth_schemes() {
        let mut vars = runtime_env();
        vars.insert("IOTEDGE_AUTHSCHEME", "x509");
        assert!(read(&vars).is_err());
    }
}
