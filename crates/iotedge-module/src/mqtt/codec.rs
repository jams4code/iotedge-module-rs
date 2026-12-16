//! MQTT 3.1.1 packet codec, limited to the packets edgeHub exchanges with a module.
//!
//! IoT Hub and edgeHub accept QoS 0 and 1 only, and a module never needs
//! retained messages, wills or unsubscribe. Those features are rejected here
//! rather than carried as code paths no deployment can exercise. Both
//! directions of every supported packet are implemented so the test suite can
//! run a scripted edgeHub on the same codec.
//!
//! Reference: OASIS MQTT Version 3.1.1, sections 2 (packet format) and 3
//! (control packets).

use bytes::{Buf, BufMut, Bytes, BytesMut};

/// Largest value the variable-length "remaining length" field can carry (spec 2.2.3).
const MAX_REMAINING_LENGTH: usize = 268_435_455;

/// Quality of service levels supported by edgeHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QoS {
    AtMostOnce = 0,
    AtLeastOnce = 1,
}

impl QoS {
    fn from_bits(bits: u8) -> Result<Self, CodecError> {
        match bits {
            0 => Ok(Self::AtMostOnce),
            1 => Ok(Self::AtLeastOnce),
            2 => Err(CodecError::UnsupportedQos),
            _ => Err(CodecError::Malformed("QoS bits set to 3")),
        }
    }
}

/// CONNACK return codes (spec 3.2.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectReturnCode {
    Accepted,
    UnacceptableProtocolVersion,
    IdentifierRejected,
    ServerUnavailable,
    BadUserNameOrPassword,
    NotAuthorized,
}

impl ConnectReturnCode {
    fn from_byte(byte: u8) -> Result<Self, CodecError> {
        Ok(match byte {
            0 => Self::Accepted,
            1 => Self::UnacceptableProtocolVersion,
            2 => Self::IdentifierRejected,
            3 => Self::ServerUnavailable,
            4 => Self::BadUserNameOrPassword,
            5 => Self::NotAuthorized,
            _ => return Err(CodecError::Malformed("CONNACK return code")),
        })
    }

    fn to_byte(self) -> u8 {
        match self {
            Self::Accepted => 0,
            Self::UnacceptableProtocolVersion => 1,
            Self::IdentifierRejected => 2,
            Self::ServerUnavailable => 3,
            Self::BadUserNameOrPassword => 4,
            Self::NotAuthorized => 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Connect {
    pub(crate) client_id: String,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<Bytes>,
    pub(crate) keep_alive_secs: u16,
    pub(crate) clean_session: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnAck {
    pub(crate) session_present: bool,
    pub(crate) code: ConnectReturnCode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Publish {
    pub(crate) topic: String,
    pub(crate) payload: Bytes,
    pub(crate) qos: QoS,
    /// Packet identifier. Zero for QoS 0, non-zero otherwise (spec 2.3.1).
    pub(crate) packet_id: u16,
    pub(crate) dup: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Subscribe {
    pub(crate) packet_id: u16,
    pub(crate) filters: Vec<(String, QoS)>,
}

/// One SUBACK return code: the granted QoS, or `None` for failure (0x80).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubAck {
    pub(crate) packet_id: u16,
    pub(crate) granted: Vec<Option<QoS>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Packet {
    Connect(Connect),
    ConnAck(ConnAck),
    Publish(Publish),
    PubAck(u16),
    Subscribe(Subscribe),
    SubAck(SubAck),
    PingReq,
    PingResp,
    Disconnect,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CodecError {
    #[error("malformed remaining length")]
    MalformedRemainingLength,
    #[error("packet of {size} bytes exceeds the limit of {limit} bytes")]
    PacketTooLarge { size: usize, limit: usize },
    #[error("unsupported MQTT packet type {0}")]
    UnsupportedPacketType(u8),
    #[error("QoS 2 is not supported by IoT Edge")]
    UnsupportedQos,
    #[error("malformed packet: {0}")]
    Malformed(&'static str),
}

/// Decodes one packet from the front of `buf`.
///
/// Returns `Ok(None)` when `buf` does not hold a complete packet yet; the
/// caller reads more bytes and calls again. A packet whose declared size is
/// above `max_packet_size` is rejected as soon as its header is readable, so a
/// peer cannot make the client buffer an arbitrarily large frame.
pub(crate) fn decode(
    buf: &mut BytesMut,
    max_packet_size: usize,
) -> Result<Option<Packet>, CodecError> {
    let Some((remaining, header_len)) = peek_remaining_length(buf)? else {
        return Ok(None);
    };
    let size = header_len + remaining;
    if size > max_packet_size {
        return Err(CodecError::PacketTooLarge {
            size,
            limit: max_packet_size,
        });
    }
    if buf.len() < size {
        buf.reserve(size - buf.len());
        return Ok(None);
    }
    let first = buf[0];
    let mut body = buf.split_to(size).freeze();
    body.advance(header_len);
    parse(first, body).map(Some)
}

/// Reads the fixed header length fields without consuming anything.
fn peek_remaining_length(buf: &[u8]) -> Result<Option<(usize, usize)>, CodecError> {
    let mut value = 0usize;
    for (index, &byte) in buf.iter().skip(1).enumerate() {
        if index == 4 {
            return Err(CodecError::MalformedRemainingLength);
        }
        value |= usize::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Ok(Some((value, index + 2)));
        }
    }
    // Four continuation bytes already seen means the fifth is missing or invalid.
    if buf.len() > 4 {
        return Err(CodecError::MalformedRemainingLength);
    }
    Ok(None)
}

fn parse(first: u8, mut body: Bytes) -> Result<Packet, CodecError> {
    let packet_type = first >> 4;
    let flags = first & 0x0f;
    let packet = match packet_type {
        1 => {
            expect_flags(flags, 0, "CONNECT flags")?;
            Packet::Connect(parse_connect(&mut body)?)
        }
        2 => {
            expect_flags(flags, 0, "CONNACK flags")?;
            let ack_flags = take_u8(&mut body)?;
            if ack_flags & 0xfe != 0 {
                return Err(CodecError::Malformed("CONNACK reserved bits"));
            }
            let code = ConnectReturnCode::from_byte(take_u8(&mut body)?)?;
            Packet::ConnAck(ConnAck {
                session_present: ack_flags & 1 == 1,
                code,
            })
        }
        3 => Packet::Publish(parse_publish(flags, &mut body)?),
        4 => {
            expect_flags(flags, 0, "PUBACK flags")?;
            Packet::PubAck(take_packet_id(&mut body)?)
        }
        8 => {
            expect_flags(flags, 0b0010, "SUBSCRIBE flags")?;
            let packet_id = take_packet_id(&mut body)?;
            let mut filters = Vec::new();
            while body.has_remaining() {
                let filter = take_string(&mut body)?;
                let requested = take_u8(&mut body)?;
                if requested & 0xfc != 0 {
                    return Err(CodecError::Malformed("SUBSCRIBE reserved bits"));
                }
                filters.push((filter, QoS::from_bits(requested)?));
            }
            if filters.is_empty() {
                return Err(CodecError::Malformed("SUBSCRIBE without topic filters"));
            }
            Packet::Subscribe(Subscribe { packet_id, filters })
        }
        9 => {
            expect_flags(flags, 0, "SUBACK flags")?;
            let packet_id = take_packet_id(&mut body)?;
            let mut granted = Vec::with_capacity(body.remaining());
            while body.has_remaining() {
                granted.push(match take_u8(&mut body)? {
                    0x80 => None,
                    bits => Some(QoS::from_bits(bits)?),
                });
            }
            Packet::SubAck(SubAck { packet_id, granted })
        }
        12 => {
            expect_flags(flags, 0, "PINGREQ flags")?;
            Packet::PingReq
        }
        13 => {
            expect_flags(flags, 0, "PINGRESP flags")?;
            Packet::PingResp
        }
        14 => {
            expect_flags(flags, 0, "DISCONNECT flags")?;
            Packet::Disconnect
        }
        other => return Err(CodecError::UnsupportedPacketType(other)),
    };
    if body.has_remaining() && !matches!(packet, Packet::Publish(_)) {
        return Err(CodecError::Malformed("trailing bytes after packet"));
    }
    Ok(packet)
}

fn parse_connect(body: &mut Bytes) -> Result<Connect, CodecError> {
    if take_string(body)? != "MQTT" {
        return Err(CodecError::Malformed("CONNECT protocol name"));
    }
    if take_u8(body)? != 4 {
        return Err(CodecError::Malformed("CONNECT protocol level is not 3.1.1"));
    }
    let flags = take_u8(body)?;
    if flags & 0x01 != 0 {
        return Err(CodecError::Malformed("CONNECT reserved flag"));
    }
    if flags & 0x04 != 0 {
        return Err(CodecError::Malformed(
            "CONNECT will message is not supported",
        ));
    }
    let keep_alive_secs = take_u16(body)?;
    let client_id = take_string(body)?;
    let username = if flags & 0x80 != 0 {
        Some(take_string(body)?)
    } else {
        None
    };
    let password = if flags & 0x40 != 0 {
        Some(take_binary(body)?)
    } else {
        None
    };
    Ok(Connect {
        client_id,
        username,
        password,
        keep_alive_secs,
        clean_session: flags & 0x02 != 0,
    })
}

fn parse_publish(flags: u8, body: &mut Bytes) -> Result<Publish, CodecError> {
    if flags & 0x01 != 0 {
        return Err(CodecError::Malformed("retained PUBLISH is not supported"));
    }
    let qos = QoS::from_bits((flags >> 1) & 0x03)?;
    let dup = flags & 0x08 != 0;
    if dup && qos == QoS::AtMostOnce {
        return Err(CodecError::Malformed("DUP flag on a QoS 0 PUBLISH"));
    }
    let topic = take_string(body)?;
    if topic.is_empty() || topic.contains(['+', '#']) {
        return Err(CodecError::Malformed("PUBLISH topic name"));
    }
    let packet_id = if qos == QoS::AtMostOnce {
        0
    } else {
        take_packet_id(body)?
    };
    Ok(Publish {
        topic,
        payload: body.split_to(body.remaining()),
        qos,
        packet_id,
        dup,
    })
}

fn expect_flags(actual: u8, expected: u8, what: &'static str) -> Result<(), CodecError> {
    if actual == expected {
        Ok(())
    } else {
        Err(CodecError::Malformed(what))
    }
}

fn take_u8(body: &mut Bytes) -> Result<u8, CodecError> {
    if body.has_remaining() {
        Ok(body.get_u8())
    } else {
        Err(CodecError::Malformed("packet truncated"))
    }
}

fn take_u16(body: &mut Bytes) -> Result<u16, CodecError> {
    if body.remaining() >= 2 {
        Ok(body.get_u16())
    } else {
        Err(CodecError::Malformed("packet truncated"))
    }
}

fn take_packet_id(body: &mut Bytes) -> Result<u16, CodecError> {
    match take_u16(body)? {
        0 => Err(CodecError::Malformed("packet identifier is zero")),
        id => Ok(id),
    }
}

fn take_binary(body: &mut Bytes) -> Result<Bytes, CodecError> {
    let len = usize::from(take_u16(body)?);
    if body.remaining() < len {
        return Err(CodecError::Malformed("packet truncated"));
    }
    Ok(body.split_to(len))
}

fn take_string(body: &mut Bytes) -> Result<String, CodecError> {
    let raw = take_binary(body)?;
    let text =
        std::str::from_utf8(&raw).map_err(|_| CodecError::Malformed("string is not UTF-8"))?;
    // Spec 1.5.3: a UTF-8 encoded string must not include U+0000.
    if text.contains('\0') {
        return Err(CodecError::Malformed("string contains U+0000"));
    }
    Ok(text.to_owned())
}

/// Appends the wire form of `packet` to `out`.
pub(crate) fn encode(packet: &Packet, out: &mut BytesMut) -> Result<(), CodecError> {
    match packet {
        Packet::Connect(connect) => encode_connect(connect, out),
        Packet::ConnAck(ack) => {
            write_header(out, 0x20, 2)?;
            out.put_u8(u8::from(ack.session_present));
            out.put_u8(ack.code.to_byte());
            Ok(())
        }
        Packet::Publish(publish) => encode_publish(publish, out),
        Packet::PubAck(packet_id) => {
            write_header(out, 0x40, 2)?;
            out.put_u16(non_zero(*packet_id)?);
            Ok(())
        }
        Packet::Subscribe(subscribe) => {
            if subscribe.filters.is_empty() {
                return Err(CodecError::Malformed("SUBSCRIBE without topic filters"));
            }
            let mut remaining = 2;
            for (filter, _) in &subscribe.filters {
                remaining += string_len(filter)? + 1;
            }
            write_header(out, 0x82, remaining)?;
            out.put_u16(non_zero(subscribe.packet_id)?);
            for (filter, qos) in &subscribe.filters {
                put_string(out, filter);
                out.put_u8(*qos as u8);
            }
            Ok(())
        }
        Packet::SubAck(ack) => {
            write_header(out, 0x90, 2 + ack.granted.len())?;
            out.put_u16(non_zero(ack.packet_id)?);
            for granted in &ack.granted {
                out.put_u8(granted.map_or(0x80, |qos| qos as u8));
            }
            Ok(())
        }
        Packet::PingReq => write_header(out, 0xc0, 0),
        Packet::PingResp => write_header(out, 0xd0, 0),
        Packet::Disconnect => write_header(out, 0xe0, 0),
    }
}

fn encode_connect(connect: &Connect, out: &mut BytesMut) -> Result<(), CodecError> {
    // Variable header: protocol name (6), level (1), flags (1), keep alive (2).
    let mut remaining = 10 + string_len(&connect.client_id)?;
    let mut flags = 0u8;
    if connect.clean_session {
        flags |= 0x02;
    }
    if let Some(username) = &connect.username {
        flags |= 0x80;
        remaining += string_len(username)?;
    }
    if let Some(password) = &connect.password {
        flags |= 0x40;
        remaining += binary_len(password)?;
    }
    write_header(out, 0x10, remaining)?;
    put_string(out, "MQTT");
    out.put_u8(4);
    out.put_u8(flags);
    out.put_u16(connect.keep_alive_secs);
    put_string(out, &connect.client_id);
    if let Some(username) = &connect.username {
        put_string(out, username);
    }
    if let Some(password) = &connect.password {
        put_binary(out, password);
    }
    Ok(())
}

fn encode_publish(publish: &Publish, out: &mut BytesMut) -> Result<(), CodecError> {
    let mut first = 0x30 | ((publish.qos as u8) << 1);
    let mut remaining = string_len(&publish.topic)? + publish.payload.len();
    if publish.qos == QoS::AtLeastOnce {
        non_zero(publish.packet_id)?;
        remaining += 2;
        if publish.dup {
            first |= 0x08;
        }
    }
    write_header(out, first, remaining)?;
    put_string(out, &publish.topic);
    if publish.qos == QoS::AtLeastOnce {
        out.put_u16(publish.packet_id);
    }
    out.put_slice(&publish.payload);
    Ok(())
}

fn write_header(out: &mut BytesMut, first: u8, remaining: usize) -> Result<(), CodecError> {
    if remaining > MAX_REMAINING_LENGTH {
        return Err(CodecError::PacketTooLarge {
            size: remaining,
            limit: MAX_REMAINING_LENGTH,
        });
    }
    out.reserve(5 + remaining);
    out.put_u8(first);
    let mut value = remaining;
    loop {
        // Truncation is the encoding: seven bits per byte, high bit as continuation.
        #[allow(clippy::cast_possible_truncation)]
        let mut byte = (value % 128) as u8;
        value /= 128;
        if value > 0 {
            byte |= 0x80;
        }
        out.put_u8(byte);
        if value == 0 {
            return Ok(());
        }
    }
}

fn non_zero(packet_id: u16) -> Result<u16, CodecError> {
    if packet_id == 0 {
        Err(CodecError::Malformed("packet identifier is zero"))
    } else {
        Ok(packet_id)
    }
}

fn string_len(value: &str) -> Result<usize, CodecError> {
    binary_len(value.as_bytes())
}

fn binary_len(value: &[u8]) -> Result<usize, CodecError> {
    if value.len() > usize::from(u16::MAX) {
        return Err(CodecError::Malformed(
            "string or binary field longer than 65535 bytes",
        ));
    }
    Ok(2 + value.len())
}

fn put_string(out: &mut BytesMut, value: &str) {
    put_binary(out, value.as_bytes());
}

fn put_binary(out: &mut BytesMut, value: &[u8]) {
    // Callers validated the length through `binary_len` while sizing the header.
    #[allow(clippy::cast_possible_truncation)]
    out.put_u16(value.len() as u16);
    out.put_slice(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 1024 * 1024;

    fn roundtrip(packet: &Packet) {
        let mut wire = BytesMut::new();
        encode(packet, &mut wire).expect("encode");
        let decoded = decode(&mut wire, LIMIT)
            .expect("decode")
            .expect("complete packet");
        assert_eq!(&decoded, packet);
        assert!(wire.is_empty(), "decoder must consume exactly one packet");
    }

    fn sample_packets() -> Vec<Packet> {
        vec![
            Packet::Connect(Connect {
                client_id: "device-1/machine-telemetry".into(),
                username: Some(
                    "hub.azure-devices.net/device-1/machine-telemetry/?api-version=2018-06-30"
                        .into(),
                ),
                password: Some(Bytes::from_static(b"SharedAccessSignature sr=x&sig=y&se=1")),
                keep_alive_secs: 60,
                clean_session: false,
            }),
            Packet::ConnAck(ConnAck {
                session_present: true,
                code: ConnectReturnCode::Accepted,
            }),
            Packet::ConnAck(ConnAck {
                session_present: false,
                code: ConnectReturnCode::NotAuthorized,
            }),
            Packet::Publish(Publish {
                topic: "devices/d/modules/m/messages/events/%24.on=telemetry".into(),
                payload: Bytes::from_static(b"{\"rpm\":1200}"),
                qos: QoS::AtLeastOnce,
                packet_id: 7,
                dup: true,
            }),
            Packet::Publish(Publish {
                topic: "$iothub/twin/GET/?$rid=1".into(),
                payload: Bytes::new(),
                qos: QoS::AtMostOnce,
                packet_id: 0,
                dup: false,
            }),
            Packet::PubAck(65535),
            Packet::Subscribe(Subscribe {
                packet_id: 2,
                filters: vec![
                    ("$iothub/methods/POST/#".into(), QoS::AtMostOnce),
                    ("a/#".into(), QoS::AtLeastOnce),
                ],
            }),
            Packet::SubAck(SubAck {
                packet_id: 2,
                granted: vec![Some(QoS::AtMostOnce), None],
            }),
            Packet::PingReq,
            Packet::PingResp,
            Packet::Disconnect,
        ]
    }

    #[test]
    fn every_supported_packet_roundtrips() {
        for packet in sample_packets() {
            roundtrip(&packet);
        }
    }

    #[test]
    fn connect_matches_the_wire_layout_from_the_spec() {
        let connect = Packet::Connect(Connect {
            client_id: "c".into(),
            username: None,
            password: None,
            keep_alive_secs: 10,
            clean_session: true,
        });
        let mut wire = BytesMut::new();
        encode(&connect, &mut wire).unwrap();
        assert_eq!(
            &wire[..],
            &[
                0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 4, 0x02, 0, 10, 0, 1, b'c'
            ],
        );
    }

    #[test]
    fn remaining_length_uses_the_variable_length_encoding() {
        // Spec 2.2.3 boundaries: 127 fits one byte, 128 needs two, 16_383 two, 16_384 three.
        for (len, header) in [
            (127usize, 2usize),
            (128, 3),
            (16_383, 3),
            (16_384, 4),
            (2_097_152, 5),
        ] {
            let publish = Packet::Publish(Publish {
                topic: "t".into(),
                payload: Bytes::from(vec![0u8; len - 3]),
                qos: QoS::AtMostOnce,
                packet_id: 0,
                dup: false,
            });
            let mut wire = BytesMut::new();
            encode(&publish, &mut wire).unwrap();
            assert_eq!(wire.len(), header + len, "remaining length {len}");
            roundtrip_with_limit(&publish, 4 * 1024 * 1024);
        }
    }

    fn roundtrip_with_limit(packet: &Packet, limit: usize) {
        let mut wire = BytesMut::new();
        encode(packet, &mut wire).unwrap();
        assert_eq!(decode(&mut wire, limit).unwrap().as_ref(), Some(packet));
    }

    #[test]
    fn partial_input_waits_for_more_bytes() {
        let mut wire = BytesMut::new();
        for packet in sample_packets() {
            encode(&packet, &mut wire).unwrap();
        }
        let mut feed = BytesMut::new();
        let mut decoded = Vec::new();
        for byte in wire {
            feed.put_u8(byte);
            while let Some(packet) = decode(&mut feed, LIMIT).unwrap() {
                decoded.push(packet);
            }
        }
        assert_eq!(decoded, sample_packets());
    }

    #[test]
    fn oversized_packet_is_rejected_from_its_header() {
        // Header announces 300 bytes; only the header has arrived.
        let mut wire = BytesMut::from(&[0x30, 0xac, 0x02][..]);
        assert_eq!(
            decode(&mut wire, 256),
            Err(CodecError::PacketTooLarge {
                size: 303,
                limit: 256
            })
        );
    }

    #[test]
    fn five_byte_remaining_length_is_malformed() {
        let mut wire = BytesMut::from(&[0x30, 0xff, 0xff, 0xff, 0xff, 0x01][..]);
        assert_eq!(
            decode(&mut wire, LIMIT),
            Err(CodecError::MalformedRemainingLength)
        );
    }

    #[test]
    fn qos_2_and_retained_messages_are_rejected() {
        let mut qos2 = BytesMut::from(&[0x34, 5, 0, 1, b't', 0, 1][..]);
        assert_eq!(decode(&mut qos2, LIMIT), Err(CodecError::UnsupportedQos));
        let mut retained = BytesMut::from(&[0x31, 3, 0, 1, b't'][..]);
        assert!(matches!(
            decode(&mut retained, LIMIT),
            Err(CodecError::Malformed(_))
        ));
    }

    #[test]
    fn zero_packet_identifier_is_rejected_both_ways() {
        let mut wire = BytesMut::from(&[0x40, 2, 0, 0][..]);
        assert!(matches!(
            decode(&mut wire, LIMIT),
            Err(CodecError::Malformed(_))
        ));
        assert!(encode(&Packet::PubAck(0), &mut BytesMut::new()).is_err());
    }

    #[test]
    fn subscribe_must_carry_the_reserved_flag_bits() {
        let mut wire = BytesMut::new();
        encode(
            &Packet::Subscribe(Subscribe {
                packet_id: 1,
                filters: vec![("a".into(), QoS::AtMostOnce)],
            }),
            &mut wire,
        )
        .unwrap();
        wire[0] = 0x80;
        assert!(matches!(
            decode(&mut wire, LIMIT),
            Err(CodecError::Malformed(_))
        ));
    }

    #[test]
    fn random_input_never_panics() {
        // Cheap deterministic fuzzing: the decoder must return an error or wait,
        // never panic, on arbitrary bytes from a misbehaving peer.
        let mut rng = fastrand::Rng::with_seed(0x5eed);
        for _ in 0..20_000 {
            let len = rng.usize(0..64);
            let mut wire: BytesMut = (0..len)
                .map(|_| rng.u8(..))
                .collect::<Vec<_>>()
                .as_slice()
                .into();
            while let Ok(Some(_)) = decode(&mut wire, 4096) {}
        }
    }
}
