use bincode::Options;
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 0;

/// Maximum wire message size accepted by [`decode`] (256 KiB). Prevents an
/// untrusted peer from triggering multi-gigabyte allocations via forged
/// bincode length prefixes.
pub const MAX_WIRE_MESSAGE_BYTES: u64 = 256 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum InputEvent {
    MouseMove { x: f32, y: f32 },
    MouseButton { button: MouseButton, pressed: bool },
    MouseScroll { dx: f32, dy: f32 },
    KeyDown { hid_usage: u16 },
    KeyUp { hid_usage: u16 },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ControlMessage {
    Hello {
        protocol_version: u32,
        client_name: String,
    },
    SetBitrateKbps(u32),
    RequestKeyframe,
    HostInfo {
        display_width: u32,
        display_height: u32,
        refresh_hz: u32,
    },
}

/// A single message on the bidirectional `control` DataChannel.
///
/// Multiplexes input events (client → host) and control messages (either
/// direction) over one channel so the transport layer has a single wire type.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ChannelMessage {
    Input(InputEvent),
    Control(ControlMessage),
}

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("bincode: {0}")]
    Bincode(#[from] bincode::Error),
}

fn wire_options() -> impl Options {
    // Matches `bincode::serialize`'s wire format (little-endian fixed-size ints)
    // while bounding deserialization allocations and rejecting trailing garbage.
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .reject_trailing_bytes()
        .with_limit(MAX_WIRE_MESSAGE_BYTES)
}

pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, WireError> {
    Ok(wire_options().serialize(value)?)
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, WireError> {
    if (bytes.len() as u64) > MAX_WIRE_MESSAGE_BYTES {
        return Err(WireError::Bincode(Box::new(bincode::ErrorKind::SizeLimit)));
    }
    Ok(wire_options().deserialize(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_input(ev: InputEvent) {
        let bytes = encode(&ev).expect("encode");
        let back: InputEvent = decode(&bytes).expect("decode");
        // InputEvent has no PartialEq; compare via re-encoding (stable for bincode).
        let bytes2 = encode(&back).expect("re-encode");
        assert_eq!(
            bytes, bytes2,
            "round-trip changed the wire bytes for {ev:?}"
        );
    }

    #[test]
    fn input_events_round_trip() {
        roundtrip_input(InputEvent::MouseMove { x: 12.5, y: -3.0 });
        roundtrip_input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        roundtrip_input(InputEvent::MouseButton {
            button: MouseButton::X2,
            pressed: false,
        });
        roundtrip_input(InputEvent::MouseScroll { dx: 0.0, dy: 4.0 });
        roundtrip_input(InputEvent::KeyDown { hid_usage: 0x04 });
        roundtrip_input(InputEvent::KeyUp { hid_usage: 0xFFFF });
    }

    #[test]
    fn control_messages_round_trip() {
        for msg in [
            ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_name: "client-α".to_string(),
            },
            ControlMessage::SetBitrateKbps(8_000),
            ControlMessage::RequestKeyframe,
            ControlMessage::HostInfo {
                display_width: 2560,
                display_height: 1440,
                refresh_hz: 120,
            },
        ] {
            let bytes = encode(&msg).expect("encode");
            let back: ControlMessage = decode(&bytes).expect("decode");
            assert_eq!(encode(&back).unwrap(), bytes);
        }
    }

    #[test]
    fn decode_rejects_garbage() {
        // A single byte cannot be a valid enum discriminant + payload.
        let err = decode::<ControlMessage>(&[0xFF]);
        assert!(err.is_err(), "garbage bytes should fail to decode");
    }

    #[test]
    fn mouse_button_variants_are_distinct_on_the_wire() {
        let l = encode(&MouseButton::Left).unwrap();
        let r = encode(&MouseButton::Right).unwrap();
        assert_ne!(l, r);
    }

    #[test]
    fn decode_rejects_allocation_bomb_and_survives_1500_mutated_inputs() {
        // ControlMessage::Hello (variant 0) + protocol_version=0 + client_name length = 4 GiB.
        // Unbounded bincode::deserialize would attempt a 4 GiB Vec/String allocation and OOM/panic.
        let mut bomb = Vec::new();
        bomb.extend_from_slice(&0u32.to_le_bytes()); // ControlMessage::Hello discriminant
        bomb.extend_from_slice(&0u32.to_le_bytes()); // protocol_version
        bomb.extend_from_slice(&(u32::MAX as u64).to_le_bytes()); // 4 GiB string length
        assert!(
            decode::<ControlMessage>(&bomb).is_err(),
            "allocation bomb must be rejected by size limit"
        );

        let mut channel_bomb = Vec::new();
        channel_bomb.extend_from_slice(&1u32.to_le_bytes()); // ChannelMessage::Control
        channel_bomb.extend_from_slice(&bomb);
        assert!(decode::<ChannelMessage>(&channel_bomb).is_err());

        // Deterministic PRNG fuzzing of decode across 1,500 adversarial byte payloads.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let valid_seed = encode(&ChannelMessage::Control(ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "fuzz".into(),
        }))
        .unwrap();
        for i in 0..1500 {
            let payload: Vec<u8> = if i % 3 == 0 {
                let mut mutated = valid_seed.clone();
                let flips = 1 + (next() as usize % 4);
                for _ in 0..flips {
                    let idx = next() as usize % mutated.len();
                    mutated[idx] ^= (next() & 0xff) as u8;
                }
                mutated
            } else {
                let len = (next() as usize) % 96;
                (0..len).map(|_| (next() & 0xff) as u8).collect()
            };
            let _ = decode::<ChannelMessage>(&payload);
            let _ = decode::<ControlMessage>(&payload);
            let _ = decode::<InputEvent>(&payload);
        }
    }
}
