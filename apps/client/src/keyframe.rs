//! Decides when to ask the host for a fresh keyframe.
//!
//! Every H.264 frame builds on the ones before it, so a lost packet damages the
//! picture until the next keyframe. Hosts send those rarely: some encoders only
//! ever do so on request.

use std::time::Duration;
use tokio::time::Instant;

/// Time to let one request take effect before asking again.
const REQUEST_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub struct KeyframeRequester {
    next_sequence: Option<u16>,
    /// RTP timestamp of a keyframe that has arrived without gaps so far.
    arriving: Option<u32>,
    /// Whether that keyframe's picture data has started, not just its headers.
    arriving_picture: bool,
    /// The picture is missing something only a keyframe can restore.
    damaged: bool,
    earliest_request: Option<Instant>,
}

impl KeyframeRequester {
    pub fn new() -> Self {
        Self {
            next_sequence: None,
            arriving: None,
            arriving_picture: false,
            damaged: true,
            earliest_request: None,
        }
    }

    /// Track one video packet. Returns `false` for one that arrives after its
    /// successors: the decoder has moved on, so it would only do more damage.
    pub fn on_packet(
        &mut self,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        now: Instant,
    ) -> bool {
        // The stream starts with a keyframe. Give it time to arrive.
        self.earliest_request.get_or_insert(now + REQUEST_INTERVAL);

        let ahead = sequence.wrapping_sub(self.next_sequence.unwrap_or(sequence));
        if ahead > u16::MAX / 2 {
            return false;
        }
        self.next_sequence = Some(sequence.wrapping_add(1));
        if ahead > 0 {
            self.mark_damaged();
        }

        let content = H264Content::of(payload);
        if content.sps {
            // Hosts put the parameter sets in front of every keyframe, so this
            // is its first packet.
            self.arriving = Some(timestamp);
            self.arriving_picture = false;
        }
        if self.arriving == Some(timestamp) {
            self.arriving_picture |= content.idr;
            if marker && self.arriving_picture {
                self.damaged = false;
                self.arriving = None;
            }
        }
        true
    }

    pub fn mark_damaged(&mut self) {
        self.damaged = true;
        self.arriving = None;
    }

    /// When to send the next request, if one is needed.
    pub fn request_at(&self) -> Option<Instant> {
        self.earliest_request.filter(|_| self.damaged)
    }

    pub fn on_request(&mut self, now: Instant) {
        self.earliest_request = Some(now + REQUEST_INTERVAL);
    }
}

/// What a packet carries that matters for finding whole keyframes.
#[derive(Debug, Default, PartialEq)]
struct H264Content {
    sps: bool,
    idr: bool,
}

impl H264Content {
    /// Read the NAL unit types of an RTP payload (RFC 6184).
    fn of(payload: &[u8]) -> Self {
        let mut content = Self::default();
        let mut add = |header: u8| match header & 0x1f {
            5 => content.idr = true,
            7 => content.sps = true,
            _ => {}
        };
        match payload {
            // STAP-A: several units, each after a 16-bit length.
            [header, rest @ ..] if header & 0x1f == 24 => {
                let mut rest = rest;
                while let [high, low, unit @ ..] = rest {
                    let length = u16::from_be_bytes([*high, *low]) as usize;
                    if length == 0 {
                        rest = unit;
                        continue;
                    }
                    let Some(nalu) = unit.get(..length) else {
                        // Truncated STAP-A NAL unit: stop parsing rather than
                        // misclassifying partial/corrupted bytes as SPS/IDR.
                        break;
                    };
                    if let Some(first) = nalu.first() {
                        add(*first);
                    }
                    rest = &unit[length..];
                }
            }
            // FU-A: one piece of a unit, with the unit's type in the second byte
            // and at least one payload byte; S=1 and E=1 simultaneously is invalid (RFC 6184 §5.8).
            [header, fragment, _, ..] if header & 0x1f == 28 && (fragment & 0xc0) != 0xc0 => {
                add(*fragment)
            }
            [header, ..] if (header & 0x1f) != 28 => add(*header),
            _ => {}
        }
        content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARAMETER_SETS: &[u8] = &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 1];
    const IDR_START: &[u8] = &[0x7c, 0x85, 1];
    const IDR_END: &[u8] = &[0x7c, 0x45, 1];
    const DELTA: &[u8] = &[0x41, 1];

    struct Stream {
        requester: KeyframeRequester,
        start: Instant,
    }

    impl Stream {
        fn new() -> Self {
            Self {
                requester: KeyframeRequester::new(),
                start: Instant::now(),
            }
        }

        fn at(&self, ms: u64) -> Instant {
            self.start + Duration::from_millis(ms)
        }

        /// Feed `(sequence, timestamp, marker, payload)` packets at `ms`.
        fn feed(&mut self, ms: u64, packets: &[(u16, u32, bool, &[u8])]) {
            let now = self.at(ms);
            for &(sequence, timestamp, marker, payload) in packets {
                assert!(self
                    .requester
                    .on_packet(sequence, timestamp, marker, payload, now));
            }
        }

        fn keyframe(&mut self, ms: u64, sequence: u16) {
            let timestamp = sequence.into();
            self.feed(
                ms,
                &[
                    (sequence, timestamp, false, PARAMETER_SETS),
                    (sequence.wrapping_add(1), timestamp, false, IDR_START),
                    (sequence.wrapping_add(2), timestamp, true, IDR_END),
                ],
            );
        }
    }

    #[test]
    fn an_unbroken_stream_needs_no_requests() {
        let mut s = Stream::new();
        s.keyframe(0, u16::MAX - 2);
        assert_eq!(s.requester.request_at(), None);
        // The sequence number wraps around here.
        s.feed(16, &[(0, 1, true, DELTA), (1, 2, true, DELTA)]);
        assert_eq!(s.requester.request_at(), None);
    }

    #[test]
    fn a_lost_packet_asks_until_a_whole_keyframe_arrives() {
        let mut s = Stream::new();
        s.keyframe(0, 0);
        s.feed(1000, &[(4, 10, true, DELTA)]);
        assert!(s.requester.request_at().unwrap() <= s.at(1000));
        s.requester.on_request(s.at(1000));
        assert_eq!(s.requester.request_at(), Some(s.at(1500)));

        // This keyframe loses its middle packet, so it repairs nothing.
        s.feed(
            1050,
            &[(5, 11, false, PARAMETER_SETS), (7, 11, true, IDR_END)],
        );
        assert_eq!(s.requester.request_at(), Some(s.at(1500)));
        s.feed(1066, &[(8, 12, true, DELTA)]);
        assert!(s.requester.request_at().is_some());

        s.keyframe(1100, 9);
        assert_eq!(s.requester.request_at(), None);
    }

    #[test]
    fn a_keyframe_that_lost_its_start_does_not_count() {
        let mut s = Stream::new();
        s.keyframe(0, 0);
        // Packets 3 and 4 held the parameter sets and the first slice.
        s.feed(1000, &[(5, 9, false, IDR_START), (6, 9, true, IDR_END)]);
        assert!(s.requester.request_at().is_some());
    }

    #[test]
    fn a_missing_first_keyframe_is_asked_for_after_a_while() {
        let mut s = Stream::new();
        s.feed(0, &[(40, 1, true, DELTA)]);
        assert_eq!(s.requester.request_at(), Some(s.at(500)));
    }

    #[test]
    fn late_and_repeated_packets_are_dropped() {
        let mut s = Stream::new();
        s.keyframe(0, 0);
        let now = s.at(10);
        assert!(!s.requester.on_packet(1, 0, false, IDR_START, now));
        assert!(!s.requester.on_packet(u16::MAX, 0, false, DELTA, now));
        assert_eq!(s.requester.request_at(), None);
    }

    #[test]
    fn reads_unit_types_from_every_packet_form() {
        let content = |payload: &[u8]| {
            let H264Content { sps, idr } = H264Content::of(payload);
            (sps, idr)
        };
        assert_eq!(content(PARAMETER_SETS), (true, false));
        assert_eq!(content(&[0x67, 1]), (true, false));
        assert_eq!(content(&[0x65, 1]), (false, true));
        assert_eq!(content(IDR_START), (false, true));
        assert_eq!(content(DELTA), (false, false));
        // Truncated input must not panic, and truncated STAP-A units must not
        // falsely trigger SPS/IDR classification.
        for payload in [
            &[][..],
            &[24],
            &[24, 0],
            &[24, 0, 9],
            &[24, 0, 9, 0x67],
            &[28],
            &[28, 0x85],       // header-only FU-A with no payload bytes
            &[28, 0xc5, 0x01], // invalid FU-A with both S and E set
        ] {
            assert_eq!(content(payload), (false, false), "payload={payload:?}");
        }
    }

    #[test]
    fn fuzz_rtp_stap_a_and_fu_a_2000_adversarial_packets() {
        let mut state: u64 = 0xcafe_babe_1337_beef;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let mut req = KeyframeRequester::new();
        let start = Instant::now();
        for i in 0..2000u32 {
            let payload: Vec<u8> = match i % 5 {
                0 => {
                    // Mutated STAP-A with arbitrary 16-bit unit lengths (0, huge, exact, truncated).
                    let mut v = vec![(next() as u8 & 0xe0) | 24];
                    let units = 1 + (next() as usize % 6);
                    for _ in 0..units {
                        let declared = match next() % 4 {
                            0 => 0u16,
                            1 => u16::MAX,
                            2 => (next() as u16) % 32,
                            _ => 2,
                        };
                        v.extend_from_slice(&declared.to_be_bytes());
                        let actual = (next() as usize) % 16;
                        for _ in 0..actual {
                            v.push((next() & 0xff) as u8);
                        }
                    }
                    v
                }
                1 => {
                    // Mutated FU-A with arbitrary S/E/R flags and lengths (1..32).
                    let len = 1 + (next() as usize % 32);
                    let mut v = Vec::with_capacity(len);
                    v.push((next() as u8 & 0xe0) | 28);
                    for _ in 1..len {
                        v.push((next() & 0xff) as u8);
                    }
                    v
                }
                2 => {
                    // Single NAL unit (types 0..31).
                    let len = 1 + (next() as usize % 16);
                    (0..len).map(|_| (next() & 0xff) as u8).collect()
                }
                3 => {
                    // Truncated STAP-A claiming SPS/IDR beyond buffer end.
                    let nal = if i % 2 == 0 { 0x67 } else { 0x65 };
                    vec![24, 0x00, 0x20, nal, 0x01, 0x02]
                }
                _ => {
                    let len = (next() as usize) % 64;
                    (0..len).map(|_| (next() & 0xff) as u8).collect()
                }
            };

            let c = H264Content::of(&payload);
            if i % 5 == 3 {
                assert_eq!(
                    c,
                    H264Content::default(),
                    "truncated STAP-A falsely marked SPS/IDR"
                );
            }
            let seq = (next() & 0xffff) as u16;
            let ts = (next() & 0xffff_ffff) as u32;
            let marker = (next() & 1) == 1;
            let now = start + Duration::from_millis(u64::from(i));
            let _ = req.on_packet(seq, ts, marker, &payload, now);
            let _ = req.request_at();
        }
    }
}
