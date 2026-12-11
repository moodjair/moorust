//! AVDTP, the protocol that sets up and starts an audio stream (A2DP runs on it): the
//! messages of its signalling channel and the SBC capabilities inside them. Everything
//! here that reads reads what a remote device sent: bounded, and never a panic.

use crate::sbc::{Config, Mode};

pub const DISCOVER: u8 = 0x01;
pub const GET_CAPABILITIES: u8 = 0x02;
pub const SET_CONFIGURATION: u8 = 0x03;
pub const GET_CONFIGURATION: u8 = 0x04;
pub const OPEN: u8 = 0x06;
pub const START: u8 = 0x07;
pub const CLOSE: u8 = 0x08;
pub const SUSPEND: u8 = 0x09;
pub const ABORT: u8 = 0x0A;
pub const GET_ALL_CAPABILITIES: u8 = 0x0C;
pub const DELAY_REPORT: u8 = 0x0D;

pub const COMMAND: u8 = 0;
pub const GENERAL_REJECT: u8 = 1;
pub const ACCEPT: u8 = 2;
pub const REJECT: u8 = 3;

const MEDIA_TRANSPORT: u8 = 1;
const MEDIA_CODEC: u8 = 7;
const CODEC_SBC: u8 = 0;

pub const ERR_BAD_ACP_SEID: u8 = 0x12;
pub const ERR_UNSUPPORTED_CONFIGURATION: u8 = 0x29;
pub const ERR_BAD_STATE: u8 = 0x31;

/// Bit rate to aim for: the specification's "high quality" for joint stereo at 48 kHz.
pub const BITPOOL: u8 = 51;

#[derive(Debug, PartialEq)]
pub struct Message<'a> {
    pub label: u8,
    pub kind: u8,
    pub signal: u8,
    pub data: &'a [u8],
}

/// A message in one packet. Fragments are not taken: nothing a sink says to a source
/// comes near the smallest packet size.
pub fn parse(packet: &[u8]) -> Option<Message<'_>> {
    let (&first, rest) = packet.split_first()?;
    if (first >> 2) & 3 != 0 {
        return None;
    }
    let kind = first & 3;
    let (&signal, data) = rest.split_first()?;
    Some(Message { label: first >> 4, kind, signal: signal & 0x3f, data })
}

pub fn message(label: u8, kind: u8, signal: u8, data: &[u8]) -> Vec<u8> {
    let mut v = vec![(label & 0x0f) << 4 | kind, signal];
    v.extend(data);
    v
}

/// A stream endpoint the other side offers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Endpoint {
    pub seid: u8,
    pub in_use: bool,
    pub audio: bool,
    pub sink: bool,
}

/// The answer to Discover.
pub fn endpoints(data: &[u8]) -> Vec<Endpoint> {
    data.as_chunks::<2>()
        .0
        .iter()
        .take(32)
        .map(|e| Endpoint { seid: e[0] >> 2, in_use: e[0] & 2 != 0, audio: e[1] >> 4 == 0, sink: e[1] & 8 != 0 })
        .filter(|e| e.seid != 0)
        .collect()
}

/// What an endpoint can do with SBC: the four bytes of its codec capability.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SbcCaps {
    pub bits: [u8; 2],
    pub min_bitpool: u8,
    pub max_bitpool: u8,
}

/// The SBC part of a capability or configuration list (category, length, data, ...).
pub fn sbc_capability(mut data: &[u8]) -> Option<SbcCaps> {
    while let [category, length, rest @ ..] = data {
        let body = rest.get(..*length as usize)?;
        if *category == MEDIA_CODEC {
            if let [media, codec, a, b, min, max] = body {
                if media >> 4 == 0 && *codec == CODEC_SBC {
                    return Some(SbcCaps { bits: [*a, *b], min_bitpool: *min, max_bitpool: *max });
                }
            }
        }
        data = &rest[body.len()..];
    }
    None
}

/// The list with media transport and one SBC capability.
pub fn capability_list(caps: SbcCaps) -> Vec<u8> {
    vec![MEDIA_TRANSPORT, 0, MEDIA_CODEC, 6, 0x00, CODEC_SBC, caps.bits[0], caps.bits[1], caps.min_bitpool, caps.max_bitpool]
}

/// What we offer as a source: 48 kHz and everything else our encoder does.
pub const OURS: SbcCaps = SbcCaps { bits: [0x10 | 0x0F, 0xF0 | 0x04 | 0x03], min_bitpool: 2, max_bitpool: 53 };

/// The encoder settings for a sink with these capabilities, and the choice written as a
/// configuration (one bit per field). None when it cannot take 48 kHz with 8 subbands,
/// which every A2DP sink must.
pub fn choose(theirs: SbcCaps) -> Option<(Config, SbcCaps)> {
    let [a, b] = theirs.bits;
    if a & 0x10 == 0 || b & 0x04 == 0 {
        return None;
    }
    let (mode, mode_bit) = [(Mode::Joint, 0x01), (Mode::Stereo, 0x02), (Mode::Dual, 0x04), (Mode::Mono, 0x08)].into_iter().find(|(_, bit)| a & bit != 0)?;
    let (blocks, block_bit) = [(16, 0x10), (12, 0x20), (8, 0x40), (4, 0x80)].into_iter().find(|(_, bit)| b & bit != 0)?;
    let (snr, method_bit) = if b & 0x01 != 0 {
        (false, 0x01)
    } else if b & 0x02 != 0 {
        (true, 0x02)
    } else {
        return None;
    };
    let low = theirs.min_bitpool.max(2);
    let high = theirs.max_bitpool.min(Config::most_bitpool(mode));
    if low > high {
        return None;
    }
    // Dual channel spends the bitpool once per channel.
    let want = if mode == Mode::Dual || mode == Mode::Mono { 31 } else { BITPOOL };
    let bitpool = want.clamp(low, high);
    let chosen = SbcCaps { bits: [0x10 | mode_bit, block_bit | 0x04 | method_bit], min_bitpool: bitpool, max_bitpool: bitpool };
    Some((Config { mode, blocks, snr, bitpool }, chosen))
}

/// The settings a sink chose for us (it drives the setup): exactly one bit of each, and
/// within what we offered.
pub fn accept(chosen: SbcCaps) -> Option<Config> {
    let [a, b] = chosen.bits;
    if a >> 4 != 0x1 || (a & 0x0f).count_ones() != 1 || (b >> 4).count_ones() != 1 || b & 0x0c != 0x04 || (b & 0x03).count_ones() != 1 {
        return None;
    }
    choose(chosen).map(|(config, _)| config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers() {
        // Discover from an initiator, transaction 3.
        assert_eq!(parse(&[0x30, 0x01]), Some(Message { label: 3, kind: COMMAND, signal: DISCOVER, data: &[] }));
        assert_eq!(message(3, ACCEPT, DISCOVER, &[0x04, 0x08]), vec![0x32, 0x01, 0x04, 0x08]);
        // A fragment, and packets cut short.
        assert_eq!(parse(&[0x34, 2, 1]), None);
        assert_eq!(parse(&[0x30]), None);
        assert_eq!(parse(&[]), None);
    }

    #[test]
    fn discover_answer() {
        // Two audio sinks (SEID 1 and 2, the second in use) and a video one.
        let e = endpoints(&[0x04, 0x08, 0x0A, 0x08, 0x0C, 0x18]);
        assert_eq!(e[0], Endpoint { seid: 1, in_use: false, audio: true, sink: true });
        assert!(e[1].in_use && e[1].seid == 2);
        assert!(!e[2].audio);
        assert_eq!(endpoints(&[0x04]).len(), 0);
        assert!(endpoints(&[0x04; 4000]).len() <= 32);
    }

    /// A Get Capabilities answer as earbuds send it: media transport, SBC with all
    /// settings and bitpool 2 to 53, content protection, delay reporting.
    const EARBUDS: [u8; 17] = [0x01, 0x00, 0x07, 0x06, 0x00, 0x00, 0x3F, 0xFF, 0x02, 0x35, 0x04, 0x02, 0x02, 0x00, 0x08, 0x00, 0x00];

    #[test]
    fn capabilities_and_choice() {
        let caps = sbc_capability(&EARBUDS[..15]).unwrap();
        assert_eq!(caps, SbcCaps { bits: [0x3F, 0xFF], min_bitpool: 2, max_bitpool: 53 });
        let (config, chosen) = choose(caps).unwrap();
        assert_eq!(config, Config { mode: Mode::Joint, blocks: 16, snr: false, bitpool: 51 });
        assert_eq!(capability_list(chosen), vec![1, 0, 7, 6, 0, 0, 0x11, 0x15, 51, 51]);
        assert_eq!(accept(chosen), Some(config));
        // All bits set is a capability, not a configuration.
        assert_eq!(accept(caps), None);
        // A modest sink: stereo, 8 blocks, SNR, bitpool up to 35.
        let (c, _) = choose(SbcCaps { bits: [0x12, 0x46], min_bitpool: 2, max_bitpool: 35 }).unwrap();
        assert_eq!(c, Config { mode: Mode::Stereo, blocks: 8, snr: true, bitpool: 35 });
        // No 48 kHz, or nonsense bitpools.
        assert_eq!(choose(SbcCaps { bits: [0x2F, 0xFF], min_bitpool: 2, max_bitpool: 53 }), None);
        assert_eq!(choose(SbcCaps { bits: [0x1F, 0xFF], min_bitpool: 60, max_bitpool: 30 }), None);
        assert_eq!(choose(SbcCaps { bits: [0x1F, 0xFF], min_bitpool: 0, max_bitpool: 1 }), None);
    }

    #[test]
    fn broken_capability_lists() {
        // A length past the end, a short codec entry, another codec (AAC).
        assert_eq!(sbc_capability(&[7, 200, 0, 0]), None);
        assert_eq!(sbc_capability(&[7, 2, 0, 0]), None);
        assert_eq!(sbc_capability(&[7, 8, 0, 2, 0x80, 1, 0x8C, 0, 0, 0]), None);
        for n in 0..EARBUDS.len() {
            let _ = sbc_capability(&EARBUDS[..n]);
        }
        let _ = sbc_capability(&[0; 4096]);
    }
}
