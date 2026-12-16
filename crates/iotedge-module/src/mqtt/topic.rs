//! Topic names for module messaging, twin and direct methods on edgeHub.
//!
//! | Purpose | Direction | Topic |
//! |---|---|---|
//! | Send to output `o` | module to hub | `devices/{d}/modules/{m}/messages/events/{bag with $.on=o}/` |
//! | Receive on input `i` | hub to module | `devices/{d}/modules/{m}/inputs/{i}/{bag}` (filter `devices/{d}/modules/{m}/#`) |
//! | Read twin | module to hub | `$iothub/twin/GET/?$rid={r}` |
//! | Patch reported | module to hub | `$iothub/twin/PATCH/properties/reported/?$rid={r}` |
//! | Twin responses | hub to module | `$iothub/twin/res/{status}/?$rid={r}` |
//! | Desired updates | hub to module | `$iothub/twin/PATCH/properties/desired/?$version={v}` |
//! | Method request | hub to module | `$iothub/methods/POST/{name}/?$rid={r}` |
//! | Method response | module to hub | `$iothub/methods/res/{status}/?$rid={r}` |
//!
//! Sources: edgeHub's topic templates (`appsettings_hub.json`), its message
//! address converter, and the IoT Hub MQTT documentation.

use std::borrow::Cow;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::message::{Message, SystemProperties};

pub(crate) const TWIN_RESPONSES: &str = "$iothub/twin/res/#";
pub(crate) const DESIRED_UPDATES: &str = "$iothub/twin/PATCH/properties/desired/#";
pub(crate) const METHOD_REQUESTS: &str = "$iothub/methods/POST/#";

/// Everything but RFC 3986 unreserved characters is encoded, as the C# SDK does
/// for property bags (`$.ct` becomes `%24.ct`).
const BAG: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

// Wire keys edgeHub maps to system properties (Hub.Core SystemProperties).
const OUTPUT_NAME: &str = "$.on";
const CONTENT_TYPE: &str = "$.ct";
const CONTENT_ENCODING: &str = "$.ce";
const MESSAGE_ID: &str = "$.mid";
const CORRELATION_ID: &str = "$.cid";
const USER_ID: &str = "$.uid";
const CREATION_TIME: &str = "$.ctime";

/// Topics bound to one module identity.
#[derive(Debug, Clone)]
pub(crate) struct Topics {
    events_prefix: String,
    inputs_prefix: String,
    inputs_filter: String,
}

/// What an inbound PUBLISH is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Inbound {
    Input {
        input_name: String,
        message: Message,
    },
    TwinResponse {
        status: u16,
        request_id: String,
        version: Option<i64>,
    },
    DesiredUpdate {
        version: Option<i64>,
    },
    MethodRequest {
        method_name: String,
        request_id: String,
    },
    Unknown,
}

impl Topics {
    pub(crate) fn new(device_id: &str, module_id: &str) -> Self {
        let module = format!("devices/{device_id}/modules/{module_id}");
        Self {
            events_prefix: format!("{module}/messages/events/"),
            inputs_prefix: format!("{module}/inputs/"),
            inputs_filter: format!("{module}/#"),
        }
    }

    pub(crate) fn inputs_filter(&self) -> &str {
        &self.inputs_filter
    }

    /// Topic for sending `message` to the named output.
    pub(crate) fn output(&self, output_name: &str, message: &Message) -> String {
        let mut topic = self.events_prefix.clone();
        let mut bag = BagWriter {
            out: &mut topic,
            first: true,
        };
        bag.push(OUTPUT_NAME, output_name);
        for (key, value) in system_pairs(&message.system) {
            bag.push(key, value);
        }
        for (key, value) in &message.properties {
            bag.push(key, value);
        }
        topic.push('/');
        topic
    }

    /// Classifies an inbound topic. Inputs carry their parsed properties.
    pub(crate) fn classify(&self, topic: &str) -> Inbound {
        if let Some(rest) = topic.strip_prefix(&self.inputs_prefix) {
            let (input_name, bag) = rest.split_once('/').unwrap_or((rest, ""));
            if input_name.is_empty() {
                return Inbound::Unknown;
            }
            let mut message = Message::default();
            for (key, value) in parse_pairs(bag) {
                assign_inbound_property(&mut message, key.into_owned(), value.into_owned());
            }
            return Inbound::Input {
                input_name: input_name.to_owned(),
                message,
            };
        }
        if let Some(rest) = topic.strip_prefix("$iothub/twin/res/") {
            let (status, query) = rest
                .split_once("/?")
                .unwrap_or((rest.trim_end_matches('/'), ""));
            let Ok(status) = status.parse() else {
                return Inbound::Unknown;
            };
            let Some(request_id) = query_value(query, "$rid") else {
                return Inbound::Unknown;
            };
            let version = query_value(query, "$version").and_then(|v| v.parse().ok());
            return Inbound::TwinResponse {
                status,
                request_id,
                version,
            };
        }
        if let Some(rest) = topic.strip_prefix("$iothub/twin/PATCH/properties/desired/") {
            let query = rest.strip_prefix('?').unwrap_or(rest);
            return Inbound::DesiredUpdate {
                version: query_value(query, "$version").and_then(|v| v.parse().ok()),
            };
        }
        if let Some(rest) = topic.strip_prefix("$iothub/methods/POST/") {
            let Some((name, query)) = rest.split_once("/?") else {
                return Inbound::Unknown;
            };
            let Some(request_id) = query_value(query, "$rid") else {
                return Inbound::Unknown;
            };
            if name.is_empty() {
                return Inbound::Unknown;
            }
            return Inbound::MethodRequest {
                method_name: decode(name).into_owned(),
                request_id,
            };
        }
        Inbound::Unknown
    }
}

pub(crate) fn twin_get(request_id: &str) -> String {
    format!("$iothub/twin/GET/?$rid={request_id}")
}

pub(crate) fn twin_patch_reported(request_id: &str) -> String {
    format!("$iothub/twin/PATCH/properties/reported/?$rid={request_id}")
}

pub(crate) fn method_response(status: i32, request_id: &str) -> String {
    format!("$iothub/methods/res/{status}/?$rid={request_id}")
}

/// Size edgeHub charges against its 256 KB message limit: body plus every
/// property key and value, system properties included.
pub(crate) fn charged_size(output_name: &str, message: &Message) -> usize {
    let system: usize = system_pairs(&message.system)
        .map(|(k, v)| k.len() + v.len())
        .sum();
    let application: usize = message
        .properties
        .iter()
        .map(|(k, v)| k.len() + v.len())
        .sum();
    message.payload.len() + OUTPUT_NAME.len() + output_name.len() + system + application
}

/// Settable system properties with their wire keys. Properties edgeHub adds on
/// delivery (`SystemProperties::other`) are never sent back.
fn system_pairs(system: &SystemProperties) -> impl Iterator<Item = (&'static str, &str)> {
    [
        (CONTENT_TYPE, &system.content_type),
        (CONTENT_ENCODING, &system.content_encoding),
        (MESSAGE_ID, &system.message_id),
        (CORRELATION_ID, &system.correlation_id),
        (USER_ID, &system.user_id),
        (CREATION_TIME, &system.creation_time_utc),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.as_deref().map(|value| (key, value)))
}

struct BagWriter<'a> {
    out: &'a mut String,
    first: bool,
}

impl BagWriter<'_> {
    fn push(&mut self, key: &str, value: &str) {
        if !self.first {
            self.out.push('&');
        }
        self.first = false;
        self.out.extend(utf8_percent_encode(key, BAG));
        self.out.push('=');
        self.out.extend(utf8_percent_encode(value, BAG));
    }
}

fn assign_inbound_property(message: &mut Message, key: String, value: String) {
    let system: &mut SystemProperties = &mut message.system;
    match key.as_str() {
        CONTENT_TYPE => system.content_type = Some(value),
        CONTENT_ENCODING => system.content_encoding = Some(value),
        MESSAGE_ID => system.message_id = Some(value),
        CORRELATION_ID => system.correlation_id = Some(value),
        USER_ID => system.user_id = Some(value),
        CREATION_TIME => system.creation_time_utc = Some(value),
        // edgeHub reserves `$.`-prefixed keys plus these two for system use.
        k if k.starts_with("$.") || k == "iothub-operation" || k == "ack" => {
            system.other.push((key, value));
        }
        _ => message.properties.push((key, value)),
    }
}

/// Parses `k=v&k2=v2`. A key without `=` gets an empty value.
fn parse_pairs(bag: &str) -> impl Iterator<Item = (Cow<'_, str>, Cow<'_, str>)> {
    bag.trim_end_matches('/')
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key), decode(value))
        })
}

fn query_value(query: &str, name: &str) -> Option<String> {
    parse_pairs(query)
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// Decodes a property bag component. edgeHub is a .NET service and encodes a
/// space as `+` (form encoding), so `+` is decoded to a space first.
fn decode(component: &str) -> Cow<'_, str> {
    let plus_decoded: Cow<'_, str> = if component.contains('+') {
        Cow::Owned(component.replace('+', " "))
    } else {
        Cow::Borrowed(component)
    };
    match plus_decoded {
        Cow::Borrowed(text) => percent_decode_str(text).decode_utf8_lossy(),
        Cow::Owned(text) => Cow::Owned(percent_decode_str(&text).decode_utf8_lossy().into_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topics() -> Topics {
        Topics::new("gw01", "machine-telemetry")
    }

    #[test]
    fn output_topic_carries_output_name_and_properties() {
        let message = Message::new(&b"{}"[..])
            .with_content_type("application/json")
            .with_content_encoding("utf-8")
            .with_property("line", "4 & 5");
        assert_eq!(
            topics().output("telemetry", &message),
            "devices/gw01/modules/machine-telemetry/messages/events/\
             %24.on=telemetry&%24.ct=application%2Fjson&%24.ce=utf-8&line=4%20%26%205/"
        );
    }

    #[test]
    fn inbound_input_is_parsed_with_system_and_application_properties() {
        let topic = "devices/gw01/modules/machine-telemetry/inputs/commands/\
                     %24.cdid=gw01&%24.cmid=planner&%24.ct=application%2Fjson&%24.mid=42&shift=night+B&k=a%2Bb";
        let Inbound::Input {
            input_name,
            message,
        } = topics().classify(topic)
        else {
            panic!("not an input")
        };
        assert_eq!(input_name, "commands");
        assert_eq!(message.content_type(), Some("application/json"));
        assert_eq!(message.message_id(), Some("42"));
        assert_eq!(message.property("shift"), Some("night B"));
        assert_eq!(message.property("k"), Some("a+b"));
        let system: Vec<_> = message.system_properties().collect();
        assert_eq!(system, [("$.cdid", "gw01"), ("$.cmid", "planner")]);
    }

    #[test]
    fn input_without_properties() {
        let Inbound::Input {
            input_name,
            message,
        } = topics().classify("devices/gw01/modules/machine-telemetry/inputs/commands")
        else {
            panic!("not an input")
        };
        assert_eq!(input_name, "commands");
        assert_eq!(message.properties().count(), 0);
    }

    #[test]
    fn twin_and_method_topics_are_classified() {
        let topics = topics();
        assert_eq!(
            topics.classify("$iothub/twin/res/204/?$rid=7&$version=12"),
            Inbound::TwinResponse {
                status: 204,
                request_id: "7".into(),
                version: Some(12)
            }
        );
        assert_eq!(
            topics.classify("$iothub/twin/res/200/?$rid=8"),
            Inbound::TwinResponse {
                status: 200,
                request_id: "8".into(),
                version: None
            }
        );
        assert_eq!(
            topics.classify("$iothub/twin/PATCH/properties/desired/?$version=5"),
            Inbound::DesiredUpdate { version: Some(5) }
        );
        assert_eq!(
            topics.classify("$iothub/methods/POST/getSnapshot/?$rid=1f"),
            Inbound::MethodRequest {
                method_name: "getSnapshot".into(),
                request_id: "1f".into()
            }
        );
        assert_eq!(
            topics.classify("devices/other/modules/x/inputs/a"),
            Inbound::Unknown
        );
        assert_eq!(
            topics.classify("$iothub/methods/POST/noquery"),
            Inbound::Unknown
        );
    }

    #[test]
    fn request_topics() {
        assert_eq!(twin_get("3"), "$iothub/twin/GET/?$rid=3");
        assert_eq!(
            twin_patch_reported("4"),
            "$iothub/twin/PATCH/properties/reported/?$rid=4"
        );
        assert_eq!(
            method_response(200, "1f"),
            "$iothub/methods/res/200/?$rid=1f"
        );
        assert_eq!(
            topics().inputs_filter(),
            "devices/gw01/modules/machine-telemetry/#"
        );
    }

    #[test]
    fn charged_size_counts_body_and_properties() {
        let message = Message::new(vec![0u8; 100])
            .with_content_type("application/json")
            .with_property("ab", "cde");
        assert_eq!(
            charged_size("telemetry", &message),
            100 + (4 + 9) + (4 + 16) + (2 + 3)
        );
    }
}
