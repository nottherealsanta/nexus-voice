//! Wire formats used by the LFM voice server.
use serde::{Deserialize, Serialize};

pub const BARGE_TAG: u32 = 1 << 31;
pub const FRAME_SAMPLES: usize = 320;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Ready {
        rate: u32,
        trelis: bool,
    },
    Text {
        text: String,
        turn: u32,
    },
    Tool {
        name: String,
        text: String,
        turn: u32,
    },
    Done {
        text: Option<String>,
        turn: u32,
    },
    Error {
        text: String,
        turn: u32,
    },
    Barge {
        reason: String,
        turn: u32,
    },
    Cancelled {
        turn: u32,
    },
    Late {
        turn: u32,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Control {
    Cancel {
        turn: u32,
    },
    PlaybackStopped {
        turn: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        played_ms: Option<u64>,
    },
    Heard {
        turn: u32,
    },
    LateDeclined {
        turn: u32,
    },
}

/// Encode a 0.1–16 second 16 kHz float32 turn. Turn zero and tagged IDs are reserved.
pub fn encode_turn(turn: u32, samples: &[f32]) -> Result<Vec<u8>, &'static str> {
    if turn == 0 || turn & BARGE_TAG != 0 {
        return Err("invalid turn id");
    }
    if !(1600..=256_000).contains(&samples.len()) || samples.iter().any(|x| !x.is_finite()) {
        return Err("invalid audio");
    }
    let mut bytes = Vec::with_capacity(4 + samples.len() * 4);
    bytes.extend_from_slice(&turn.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(bytes)
}

pub fn encode_barge(turn: u32, samples: &[i16; FRAME_SAMPLES]) -> Result<Vec<u8>, &'static str> {
    if turn == 0 || turn & BARGE_TAG != 0 {
        return Err("invalid turn id");
    }
    let mut bytes = Vec::with_capacity(4 + FRAME_SAMPLES * 2);
    bytes.extend_from_slice(&(turn | BARGE_TAG).to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(bytes)
}

pub fn decode_audio(bytes: &[u8]) -> Result<(u32, Vec<i16>), &'static str> {
    if bytes.len() < 4 || !(bytes.len() - 4).is_multiple_of(2) {
        return Err("invalid audio packet");
    }
    let turn = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    let samples = bytes[4..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    Ok((turn, samples))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary_wire_format() {
        let packet = encode_turn(1, &vec![0.5; 1600]).unwrap();
        assert_eq!(&packet[..8], &[1, 0, 0, 0, 0, 0, 0, 63]);
        let mut samples = [0; FRAME_SAMPLES];
        samples[0] = -2;
        let packet = encode_barge(1, &samples).unwrap();
        assert_eq!(&packet[..6], &[1, 0, 0, 128, 254, 255]);
        assert_eq!(
            decode_audio(&[2, 0, 0, 0, 254, 255]).unwrap(),
            (2, vec![-2])
        );
        assert!(decode_audio(&[1, 2, 3]).is_err());
    }
    #[test]
    fn json_wire_format() {
        assert_eq!(
            serde_json::to_string(&Control::PlaybackStopped {
                turn: 3,
                played_ms: Some(1250)
            })
            .unwrap(),
            r#"{"type":"playback_stopped","turn":3,"played_ms":1250}"#
        );
        assert_eq!(
            serde_json::to_string(&Control::PlaybackStopped {
                turn: 3,
                played_ms: None
            })
            .unwrap(),
            r#"{"type":"playback_stopped","turn":3}"#
        );
        assert_eq!(
            serde_json::to_string(&Control::LateDeclined { turn: 4 }).unwrap(),
            r#"{"type":"late_declined","turn":4}"#
        );
        assert_eq!(
            serde_json::from_str::<ServerMessage>(r#"{"type":"late","turn":4}"#).unwrap(),
            ServerMessage::Late { turn: 4 }
        );
        assert_eq!(
            serde_json::from_str::<ServerMessage>(r#"{"type":"ready","rate":24000,"trelis":true}"#)
                .unwrap(),
            ServerMessage::Ready {
                rate: 24000,
                trelis: true
            }
        );
    }
}
