use moq_wire::{BytesKey, KeyValuePair, KeyValuePairs, VarintKey};

/// Timestamp property ID (§2.3.1.1). Even → varint.
pub const TIMESTAMP_ID: VarintKey = VarintKey::new(0x10);
/// Timescale property ID (§2.3.1.2). Even → varint.
pub const TIMESCALE_ID: VarintKey = VarintKey::new(0x08);
/// Video Frame Marking property ID (§2.3.2.2). Odd → length-prefixed bytes.
pub const VIDEO_FRAME_MARKING_ID: BytesKey = BytesKey::new(0x09);
/// Video Config property ID (§2.3.2.1). Odd → length-prefixed bytes.
pub const VIDEO_CONFIG_ID: BytesKey = BytesKey::new(0x0D);
/// Audio Config property ID (§2.3.3.1). Odd → length-prefixed bytes.
pub const AUDIO_CONFIG_ID: BytesKey = BytesKey::new(0x0F);
/// Audio Level property ID (§2.3.3.2). Even → varint.
pub const AUDIO_LEVEL_ID: VarintKey = VarintKey::new(0x0C);

/// Timestamp of the encoded media frame (§2.3.1.1).
///
/// Without a Timescale property the unit is microseconds since Unix epoch.
/// With a Timescale property the unit is Timestamp / Timescale seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp(pub u64);

/// Number of Timestamp units per second (§2.3.1.2).
///
/// Common values: 1_000_000 (µs), 48_000 (48kHz audio), 90_000 (video).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timescale(pub u64);

impl Timescale {
    /// Microseconds, the Timestamp being wall-clock time since the Unix epoch.
    pub const WALL_CLOCK: Self = Self(1_000_000);

    /// The units of an object's Timestamp (§2.3.1): its Timescale, else its track's as a Track Property (scope Track,
    /// §6.1), else [`Self::WALL_CLOCK`]. `None` for a Timescale of 0, which has no unit.
    pub fn of(object: &LocProperties, track_properties: &KeyValuePairs) -> Option<Self> {
        let timescale = object.timescale().or_else(|| track_properties.get_varint(TIMESCALE_ID).map(Self)).unwrap_or(Self::WALL_CLOCK);
        (timescale.0 != 0).then_some(timescale)
    }

    /// `value` of units `self` in units `to`.
    pub fn convert(self, value: u64, to: Self) -> u64 {
        u64::try_from(u128::from(value) * u128::from(to.0) / u128::from(self.0)).unwrap_or(u64::MAX)
    }
}

/// Video frame marking flags per [RFC 9626] (§2.3.2.2).
///
/// Carries the raw RFC 9626 frame-marking bytes as sent on the wire (1-4
/// bytes), not a packed integer:
///
/// ```text
/// byte 0: S E I D B TID[2] TID[1] TID[0]
/// byte 1: LID
/// bytes 2-3: TL0PICIDX (optional)
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrameMarking(pub Vec<u8>);

/// The flags of a frame within a layer (RFC 9626 §3.1).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameFlags {
    /// S: the first part of the frame within its layer
    pub start: bool,
    /// E: the last part of the frame within its layer
    pub end: bool,
    /// I: decodable without temporally prior frames, e.g. an IDR picture
    pub independent: bool,
    /// D: the stream stays decodable without it
    pub discardable: bool,
    /// B: of a temporal layer above 0, depends only on temporal layer 0
    pub base_layer_sync: bool,
}

impl VideoFrameMarking {
    /// The marking of a frame within the layer `temporal_id`, `layer_id` (RFC 9626 §3.1), without TL0PICIDX.
    pub fn new(flags: FrameFlags, temporal_id: u8, layer_id: u8) -> Self {
        let FrameFlags { start, end, independent, discardable, base_layer_sync } = flags;
        let bits = u8::from(start) << 7 | u8::from(end) << 6 | u8::from(independent) << 5 | u8::from(discardable) << 4 | u8::from(base_layer_sync) << 3;
        Self(vec![bits | temporal_id & 0x07, layer_id])
    }

    fn flag(&self, bit: u8) -> bool {
        self.0.first().is_some_and(|b0| b0 & bit != 0)
    }

    pub fn flags(&self) -> FrameFlags {
        FrameFlags { start: self.is_start(), end: self.is_end(), independent: self.is_independent(), discardable: self.flag(0x10), base_layer_sync: self.flag(0x08) }
    }

    /// Start of frame (S): the first part of a frame within its layer.
    pub fn is_start(&self) -> bool {
        self.flag(0x80)
    }

    /// End of frame (E): the last part of a frame within its layer.
    pub fn is_end(&self) -> bool {
        self.flag(0x40)
    }

    /// Independent frame (I) flag from byte 0 — set on keyframes.
    pub fn is_independent(&self) -> bool {
        self.flag(0x20)
    }

    /// Temporal layer (TID).
    pub fn temporal_id(&self) -> u8 {
        self.0.first().map_or(0, |b0| b0 & 0x07)
    }

    /// Spatial or quality layer (LID), 0 without one.
    pub fn layer_id(&self) -> u8 {
        self.0.get(1).copied().unwrap_or(0)
    }
}

/// Video codec configuration "extradata" (§2.3.2.1).
///
/// Maps to `VideoDecoderConfig.description` in WebCodecs (e.g.
/// `AVCDecoderConfigurationRecord` for H.264).
///
/// Wire shape used by this codebase: `[FourCC (4 bytes)][stsd sample-entry
/// body]`. The FourCC (e.g. `b"avc1"`) identifies the codec; the body is
/// everything inside the stsd entry box after its 8-byte header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoConfig(pub Vec<u8>);

/// Audio codec configuration "extradata" (§2.3.3.1).
///
/// Maps to `AudioDecoderConfig.description` in WebCodecs.
///
/// Same wire shape as [`VideoConfig`]: `[FourCC (4 bytes)][stsd sample-entry
/// body]` (e.g. FourCC `b"mp4a"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig(pub Vec<u8>);

/// Audio level and voice-activity indicator per [RFC 6464] §3 (§2.3.3.2).
///
/// Bit layout (LSBs of the varint):
/// ```text
/// bit 7 : V – voice activity flag (1 = active)
/// bits 6-0 : level – magnitude (0 = loudest, 127 = digital silence)
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioLevel(pub u8);

impl AudioLevel {
    pub fn voice_active(self) -> bool { self.0 & 0x80 != 0 }
    pub fn level(self) -> u8 { self.0 & 0x7F }
}

/// A single typed LOC Property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocProperty {
    /// Timestamp. See [`TIMESTAMP_ID`].
    Timestamp(Timestamp),
    /// Timescale. See [`TIMESCALE_ID`].
    Timescale(Timescale),
    /// Video Frame Marking. See [`VIDEO_FRAME_MARKING_ID`].
    VideoFrameMarking(VideoFrameMarking),
    /// Video Config. See [`VIDEO_CONFIG_ID`].
    VideoConfig(VideoConfig),
    /// Audio Config. See [`AUDIO_CONFIG_ID`].
    AudioConfig(AudioConfig),
    /// Audio Level. See [`AUDIO_LEVEL_ID`].
    AudioLevel(AudioLevel),
}

impl LocProperty {
    pub fn to_kvp(&self) -> KeyValuePair {
        match self {
            LocProperty::Timestamp(Timestamp(v)) => KeyValuePair::Varint(TIMESTAMP_ID, *v),
            LocProperty::Timescale(Timescale(v)) => KeyValuePair::Varint(TIMESCALE_ID, *v),
            LocProperty::VideoFrameMarking(VideoFrameMarking(bytes)) => KeyValuePair::Bytes(VIDEO_FRAME_MARKING_ID, bytes.clone()),
            LocProperty::VideoConfig(VideoConfig(data)) => KeyValuePair::Bytes(VIDEO_CONFIG_ID, data.clone()),
            LocProperty::AudioConfig(AudioConfig(data)) => KeyValuePair::Bytes(AUDIO_CONFIG_ID, data.clone()),
            LocProperty::AudioLevel(AudioLevel(v)) => KeyValuePair::Varint(AUDIO_LEVEL_ID, u64::from(*v)),
        }
    }

    /// Try to decode a [`KeyValuePair`] as a known LOC Property.
    ///
    /// Returns `None` if the ID is not a recognised LOC property.
    pub fn from_kvp(kvp: &KeyValuePair) -> Option<Self> {
        Some(match kvp {
            KeyValuePair::Varint(TIMESTAMP_ID, v) => LocProperty::Timestamp(Timestamp(*v)),
            KeyValuePair::Varint(TIMESCALE_ID, v) => LocProperty::Timescale(Timescale(*v)),
            KeyValuePair::Bytes(VIDEO_FRAME_MARKING_ID, data) => LocProperty::VideoFrameMarking(VideoFrameMarking(data.clone())),
            KeyValuePair::Bytes(VIDEO_CONFIG_ID, data) => LocProperty::VideoConfig(VideoConfig(data.clone())),
            KeyValuePair::Bytes(AUDIO_CONFIG_ID, data) => LocProperty::AudioConfig(AudioConfig(data.clone())),
            KeyValuePair::Varint(AUDIO_LEVEL_ID, v) => LocProperty::AudioLevel(AudioLevel(u8::try_from(*v).ok()?)),
            _ => return None,
        })
    }
}

/// A collection of LOC Properties for one MOQ object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocProperties(Vec<LocProperty>);

impl LocProperties {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn push(&mut self, prop: LocProperty) {
        self.0.push(prop);
    }

    pub fn iter(&self) -> impl Iterator<Item = &LocProperty> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Return the first Timestamp property if present.
    pub fn timestamp(&self) -> Option<Timestamp> {
        self.0.iter().find_map(|p| {
            if let LocProperty::Timestamp(ts) = p { Some(*ts) } else { None }
        })
    }

    /// Return the first Timescale property if present.
    pub fn timescale(&self) -> Option<Timescale> {
        self.0.iter().find_map(|p| {
            if let LocProperty::Timescale(ts) = p { Some(*ts) } else { None }
        })
    }

    /// Return the first VideoFrameMarking property if present.
    pub fn video_frame_marking(&self) -> Option<&VideoFrameMarking> {
        self.0.iter().find_map(|p| {
            if let LocProperty::VideoFrameMarking(fm) = p { Some(fm) } else { None }
        })
    }

    /// Return the first VideoConfig property if present.
    pub fn video_config(&self) -> Option<&VideoConfig> {
        self.0.iter().find_map(|p| {
            if let LocProperty::VideoConfig(cfg) = p { Some(cfg) } else { None }
        })
    }

    /// Return the first AudioConfig property if present.
    pub fn audio_config(&self) -> Option<&AudioConfig> {
        self.0.iter().find_map(|p| {
            if let LocProperty::AudioConfig(cfg) = p { Some(cfg) } else { None }
        })
    }

    /// Return the codec config, whether carried as VideoConfig or
    /// AudioConfig — for callers that only need "is there codec extradata
    /// on this object" without caring which media type it's for.
    pub fn codec_config(&self) -> Option<&[u8]> {
        self.video_config()
            .map(|c| c.0.as_slice())
            .or_else(|| self.audio_config().map(|c| c.0.as_slice()))
    }

    /// Return the first AudioLevel property if present.
    pub fn audio_level(&self) -> Option<AudioLevel> {
        self.0.iter().find_map(|p| {
            if let LocProperty::AudioLevel(lvl) = p { Some(*lvl) } else { None }
        })
    }

    /// Encode all LOC Properties as a [`KeyValuePairs`] for use in an MOQ
    /// Object Header.
    pub fn to_kvps(&self) -> KeyValuePairs {
        self.0.iter().map(LocProperty::to_kvp).collect()
    }

    /// Decode LOC Properties from a [`KeyValuePairs`] object header.
    ///
    /// Unknown properties are silently skipped.
    pub fn from_kvps(kvps: &KeyValuePairs) -> Self {
        let props = kvps
            .iter()
            .filter_map(LocProperty::from_kvp)
            .collect();
        LocProperties(props)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moq_wire::{MOQ_VERSION_DRAFT_16, Version};

    #[test]
    fn timescale_of_the_object_else_the_track_else_wall_clock() {
        let mut object = LocProperties::new();
        let track: KeyValuePairs = [KeyValuePair::Varint(TIMESCALE_ID, 90_000)].into_iter().collect();
        assert_eq!(Timescale::of(&object, &KeyValuePairs::new()), Some(Timescale::WALL_CLOCK));
        assert_eq!(Timescale::of(&object, &track), Some(Timescale(90_000)));
        object.push(LocProperty::Timescale(Timescale(48_000)));
        assert_eq!(Timescale::of(&object, &track), Some(Timescale(48_000)));
        assert_eq!(Timescale::of(&LocProperties::new(), &[KeyValuePair::Varint(TIMESCALE_ID, 0)].into_iter().collect()), None);
        assert_eq!(Timescale(90_000).convert(90_000, Timescale::WALL_CLOCK), 1_000_000);
    }

    fn roundtrip(props: &LocProperties, version: Version) -> LocProperties {
        // as object properties
        let mut buf = vec![];
        props.to_kvps().encode_uncounted(&mut version.writer(&mut buf), version).unwrap();
        let decoded_kvps = KeyValuePairs::decode_to_end(&mut version.frame_reader(&buf), version).unwrap();
        LocProperties::from_kvps(&decoded_kvps)
    }

    #[test]
    fn timestamp_roundtrip() {
        let mut props = LocProperties::new();
        props.push(LocProperty::Timestamp(Timestamp(1_700_000_000_000_000)));
        let decoded = roundtrip(&props, MOQ_VERSION_DRAFT_16);
        assert_eq!(decoded.timestamp(), Some(Timestamp(1_700_000_000_000_000)));
    }

    #[test]
    fn timescale_roundtrip() {
        let mut props = LocProperties::new();
        props.push(LocProperty::Timescale(Timescale(90_000)));
        let decoded = roundtrip(&props, MOQ_VERSION_DRAFT_16);
        assert_eq!(decoded.timescale(), Some(Timescale(90_000)));
    }

    #[test]
    fn video_frame_marking_roundtrip() {
        // byte0=0xE0 (S|E|I set), byte1=0x00 (LID=0), bytes2-3=TL0PICIDX
        let fm = VideoFrameMarking(vec![0xE0, 0x00, 0x00, 0x02]);
        let mut props = LocProperties::new();
        props.push(LocProperty::VideoFrameMarking(fm.clone()));
        let decoded = roundtrip(&props, MOQ_VERSION_DRAFT_16);
        let got = decoded.video_frame_marking().unwrap();
        assert_eq!(*got, fm);
        assert!(got.is_independent());
    }

    #[test]
    fn video_config_roundtrip() {
        let cfg = vec![0x01, 0x64, 0x00, 0x1f, 0xff];
        let mut props = LocProperties::new();
        props.push(LocProperty::VideoConfig(VideoConfig(cfg.clone())));
        let decoded = roundtrip(&props, MOQ_VERSION_DRAFT_16);
        assert_eq!(decoded.video_config().unwrap().0, cfg);
        assert_eq!(decoded.codec_config(), Some(cfg.as_slice()));
    }

    #[test]
    fn audio_config_roundtrip() {
        let cfg = vec![b'm', b'p', b'4', b'a', 0x12, 0x10];
        let mut props = LocProperties::new();
        props.push(LocProperty::AudioConfig(AudioConfig(cfg.clone())));
        let decoded = roundtrip(&props, MOQ_VERSION_DRAFT_16);
        assert_eq!(decoded.audio_config().unwrap().0, cfg);
        assert_eq!(decoded.codec_config(), Some(cfg.as_slice()));
    }

    #[test]
    fn audio_level_roundtrip() {
        let lvl = AudioLevel(0b1000_0000 | 42); // voice active, level=42
        let mut props = LocProperties::new();
        props.push(LocProperty::AudioLevel(lvl));
        let decoded = roundtrip(&props, MOQ_VERSION_DRAFT_16);
        assert_eq!(decoded.audio_level(), Some(lvl));
        assert!(decoded.audio_level().unwrap().voice_active());
        assert_eq!(decoded.audio_level().unwrap().level(), 42);
    }

    #[test]
    fn timestamp_and_audio_level_are_no_longer_ambiguous() {
        // draft-ietf-moq-loc-04 gives Audio Level its own ID (0x0C), distinct
        // from Timestamp (0x10) — draft-02 had them share an ID.
        let mut props = LocProperties::new();
        props.push(LocProperty::Timestamp(Timestamp(123)));
        props.push(LocProperty::AudioLevel(AudioLevel(42)));
        let decoded = roundtrip(&props, MOQ_VERSION_DRAFT_16);
        assert_eq!(decoded.timestamp(), Some(Timestamp(123)));
        assert_eq!(decoded.audio_level(), Some(AudioLevel(42)));
    }

    #[test]
    fn multiple_properties_roundtrip() {
        let mut props = LocProperties::new();
        props.push(LocProperty::Timestamp(Timestamp(42_000)));
        props.push(LocProperty::Timescale(Timescale(1_000_000)));
        props.push(LocProperty::VideoConfig(VideoConfig(vec![0xAB, 0xCD])));
        let decoded = roundtrip(&props, MOQ_VERSION_DRAFT_16);
        assert_eq!(decoded.timestamp(), Some(Timestamp(42_000)));
        assert_eq!(decoded.timescale(), Some(Timescale(1_000_000)));
        assert_eq!(decoded.video_config().unwrap().0, &[0xAB, 0xCD]);
    }
}

#[cfg(test)]
mod frame_marking_tests {
    use super::{FrameFlags, VideoFrameMarking};

    #[test]
    fn fields_round_trip() {
        let flags = FrameFlags { end: true, independent: true, discardable: true, ..FrameFlags::default() };
        let marking = VideoFrameMarking::new(flags, 2, 0x10);
        assert_eq!(marking.0, [0x72, 0x10]);
        assert_eq!((marking.flags(), marking.temporal_id(), marking.layer_id()), (flags, 2, 0x10));
        let synced = VideoFrameMarking::new(FrameFlags { base_layer_sync: true, ..FrameFlags::default() }, 1, 0);
        assert_eq!(synced.0, [0x09, 0]);
    }
}
