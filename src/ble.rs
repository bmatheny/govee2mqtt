use anyhow::anyhow;
use once_cell::sync::Lazy;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use serde::{Deserialize, Deserializer};
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

static MGR: Lazy<PacketManager> = Lazy::new(PacketManager::new);

/// Humidifiers whose state arrives over the AWS IoT feed in the H7145
/// layout. Only notification codecs are registered for these, so that
/// commands for them keep going through the Platform API.
pub const H7145_FEED_SKUS: &[&str] = &["H7145", "H7148"];

/// Humidifiers that report their Auto target humidity as `aa 05 03 TT`
/// with every other byte zero. The models in [`H7145_FEED_SKUS`] use a
/// looser codec for the same frame, see [`HumidifierAutoMode::decode_feed`].
const AUTO_TARGET_SKUS: &[&str] = &["H7160"];

/// Dehumidifiers that report their water bucket in the `aa 17` frame
/// over the AWS IoT feed. Only a notification codec is registered for
/// these, so commands for them keep going through the Platform API.
pub const WATER_BUCKET_SKUS: &[&str] = &["H7151", "H7152"];

/// Air purifiers that confirm each command they get through the cloud
/// with a `3a 05 MM VV` frame over the AWS IoT feed, carrying the work
/// mode and gear level they are now in. Only a notification codec is
/// registered for these, so commands for them keep going through the
/// Platform API, and every other model keeps ignoring `3a` frames.
pub const PURIFIER_ECHO_SKUS: &[&str] = &["H7123"];

#[derive(Clone, PartialEq, Eq)]
pub struct HexBytes(Vec<u8>);

impl std::fmt::Debug for HexBytes {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        fmt.write_fmt(format_args!("{:02X?}", self.0))
    }
}

#[allow(clippy::type_complexity)]
pub struct PacketCodec {
    encode: Box<dyn Fn(&dyn Any) -> anyhow::Result<Vec<u8>> + Sync + Send>,
    decode: Box<dyn Fn(&[u8]) -> anyhow::Result<GoveeBlePacket> + Sync + Send>,
    supported_skus: &'static [&'static str],
    type_id: TypeId,
}

impl PacketCodec {
    pub fn new<T: 'static>(
        supported_skus: &'static [&'static str],
        encode: impl Fn(&T) -> anyhow::Result<Vec<u8>> + 'static + Sync + Send,
        decode: impl Fn(&[u8]) -> anyhow::Result<GoveeBlePacket> + 'static + Sync + Send,
    ) -> Self {
        Self {
            encode: Box::new(move |any| {
                let type_id = TypeId::of::<T>();
                let value = any.downcast_ref::<T>().ok_or_else(|| {
                    anyhow!("cannot downcast to {type_id:?} in PacketCodec encoder")
                })?;
                (encode)(value)
            }),
            decode: Box::new(decode),
            supported_skus,
            type_id: TypeId::of::<T>(),
        }
    }
}

pub struct PacketManager {
    codec_by_sku: Mutex<HashMap<String, HashMap<TypeId, Arc<PacketCodec>>>>,
    all_codecs: Vec<Arc<PacketCodec>>,
}

impl PacketManager {
    fn map_for_sku(&self, sku: &str) -> MappedMutexGuard<'_, HashMap<TypeId, Arc<PacketCodec>>> {
        MutexGuard::map(self.codec_by_sku.lock(), |codecs| {
            codecs.entry(sku.to_string()).or_insert_with(|| {
                let mut map = HashMap::new();

                for codec in &self.all_codecs {
                    if codec.supported_skus.contains(&sku)
                        && map.insert(codec.type_id, codec.clone()).is_some()
                    {
                        eprintln!("Conflicting PacketCodecs for {sku} {:?}", codec.type_id);
                    }
                }

                map
            })
        })
    }

    fn resolve_by_sku(&self, sku: &str, type_id: &TypeId) -> anyhow::Result<Arc<PacketCodec>> {
        let map = self.map_for_sku(sku);

        map.get(type_id)
            .cloned()
            .ok_or_else(|| anyhow!("sku {sku} has no codec for type {type_id:?}"))
    }

    pub fn decode_for_sku(&self, sku: &str, data: &[u8]) -> GoveeBlePacket {
        let map = self.map_for_sku(sku);

        for codec in map.values() {
            if let Ok(value) = (codec.decode)(data) {
                return value;
            }
        }

        GoveeBlePacket::Generic(HexBytes(data.to_vec()))
    }

    pub fn encode_for_sku<T: 'static>(&self, sku: &str, value: &T) -> anyhow::Result<Vec<u8>> {
        let type_id = TypeId::of::<T>();
        let codec = self.resolve_by_sku(sku, &type_id)?;

        (codec.encode)(value)
    }

    pub fn new() -> Self {
        let mut all_codecs = vec![];

        macro_rules! encode_body {
            // Tail case: nothing to do
            ($target:expr,$input:expr,) => {};

            // Match a constant byte; emit it
            ($target:expr,$input:expr, $expected:literal, $($tail:tt)*) => {
                    $target.push($expected);
                    encode_body!($target, $input, $($tail)*);
            };

            // Match a field; emit it from the struct
            ($target:expr, $input:expr, $field_name:ident, $($tail:tt)*) => {
                    $input.$field_name.encode_param($target);
                    encode_body!($target, $input, $($tail)*);
            };
        }

        macro_rules! decode_body {
            // Tail case; verify that remaining bytes are zero
            ($target:expr, $data:expr,) => {
                while !$data.is_empty() {
                    anyhow::ensure!($data[0] == 0);
                    $data = &$data[1..];
                }
            };

            // Match a constant byte; check that it is what we expect
            ($target:expr, $data:expr, $expected:literal, $($tail:tt)*) => {
                    let maybe_byte = $data.get(0);
                    anyhow::ensure!(maybe_byte == Some(&$expected),"expected {} but got {maybe_byte:?}", $expected);
                    $data = &$data[1..];
                    decode_body!($target, $data, $($tail)*);
            };

            // Match a field; parse it into the struct
            ($target:expr, $data:expr, $field_name:ident, $($tail:tt)*) => {
                    let remain = $target.$field_name.decode_param($data)?;
                    $data = remain;
                    decode_body!($target, $data, $($tail)*);
            };
        }

        /// Helper for defining a PacketCodec.
        /// The first param is the list of SKUs which are known to support
        /// this packet.
        /// The second parameter is the name of the type which will be
        /// encoded into raw bytes when encoding. It must impl Default.
        /// The third parameter is the name of the GoveeBlePacket enum
        /// variant that holds that type.
        /// The subsequent parameters are rules that match the bytes
        /// in the packet when decoding, or form the bytes in the packet
        /// when encoding. They are listed in the same sequence that they
        /// have in the packet.
        macro_rules! packet {
            ($skus:expr, $struct:ident, $variant:ident, $($body:tt)*) => {
                PacketCodec::new(
                    $skus,
                    |input_value: &$struct| {
                        let mut bytes = vec![];
                        encode_body!(&mut bytes, input_value, $($body)*);
                        Ok(finish(bytes))
                    },
                    |data| {
                        let mut data = &data[0..data.len().saturating_sub(1)];
                        let mut value = $struct::default();
                        decode_body!(&mut value, data, $($body)*);
                        Ok(GoveeBlePacket::$variant(value))
                    }
                )
            }
        }

        all_codecs.push(packet!(
            &["H7160"],
            SetHumidifierMode,
            SetHumidifierMode,
            0x33,
            0x05,
            mode,
            param,
        ));
        all_codecs.push(packet!(
            &["H7160"],
            NotifyHumidifierMode,
            NotifyHumidifierMode,
            0xaa,
            0x05,
            0x00,
            mode,
            param,
        ));
        all_codecs.push(packet!(
            AUTO_TARGET_SKUS,
            HumidifierAutoMode,
            NotifyHumidifierAutoMode,
            0xaa,
            0x05,
            0x03,
            target_humidity,
        ));
        // H7145: `aa 05 03 TT ..`; TT is the Auto target. Some units send
        // other bytes after it (`aa 05 03 32 01`), so they are not checked.
        all_codecs.push(PacketCodec::new(
            H7145_FEED_SKUS,
            HumidifierAutoMode::encode_feed,
            HumidifierAutoMode::decode_feed,
        ));
        all_codecs.push(packet!(
            &["H7160"],
            NotifyHumidifierNightlightParams,
            NotifyHumidifierNightlight,
            0xaa,
            0x1b,
            on,
            brightness,
            r,
            g,
            b,
        ));
        all_codecs.push(packet!(
            &["H7160"],
            SetHumidifierNightlightParams,
            SetHumidifierNightlight,
            0x33,
            0x1b,
            on,
            brightness,
            r,
            g,
            b,
        ));
        // H7145: `aa 05 00 MM` is the work mode alone; the parameter
        // for each mode arrives in its own frame.
        all_codecs.push(packet!(
            H7145_FEED_SKUS,
            NotifyHumidifierWorkMode,
            NotifyHumidifierWorkMode,
            0xaa,
            0x05,
            0x00,
            mode,
        ));
        // H7145: `aa 05 01 PP` is the mist level for work mode 1 (Manual)
        all_codecs.push(packet!(
            H7145_FEED_SKUS,
            NotifyHumidifierManualLevel,
            NotifyHumidifierManualLevel,
            0xaa,
            0x05,
            0x01,
            level,
        ));
        // H7145: `aa 1b 01 OO BB` is the night light on/off and brightness.
        // Unlike the H7160 layout, it carries no colour.
        all_codecs.push(packet!(
            H7145_FEED_SKUS,
            NotifyNightlightOnOff,
            NotifyNightlightOnOff,
            0xaa,
            0x1b,
            0x01,
            on,
            brightness,
        ));
        // H7145: `aa 1b 05 13 00 SS` is the night light scene, numbered as
        // in the Platform API nightlightScene options.
        all_codecs.push(packet!(
            H7145_FEED_SKUS,
            NotifyNightlightScene,
            NotifyNightlightScene,
            0xaa,
            0x1b,
            0x05,
            0x13,
            0x00,
            scene,
        ));
        // H7145: `aa 17 .. XX YY ..`; XX (the 4th byte) is the water tank
        // state. The 3rd byte is 00 on some units and 01 on others, and
        // YY has no known meaning, so neither they nor the bytes after
        // them are checked.
        all_codecs.push(PacketCodec::new(
            H7145_FEED_SKUS,
            NotifyWaterTank::encode,
            NotifyWaterTank::decode,
        ));
        // H7151/H7152: `aa 17 .. .. .. BB`; BB (the 6th byte) is the water
        // bucket state. The other bytes change on their own (the H7152
        // sets the 4th byte while idling in Auto, the H7151 toggles the
        // 7th), so they are not checked.
        all_codecs.push(PacketCodec::new(
            WATER_BUCKET_SKUS,
            NotifyWaterBucket::encode,
            NotifyWaterBucket::decode,
        ));
        // H7123: `3a 05 MM VV ..`; MM is the work mode, numbered as in the
        // Platform API workMode options (1 gear, 3 Auto, 5 Sleep), and VV the
        // gear level (1 to 3) in mode 1, 0 in the others. The bytes after
        // them (Auto sends 0x14 in the 6th) have no known meaning.
        all_codecs.push(PacketCodec::new(
            PURIFIER_ECHO_SKUS,
            NotifyPurifierMode::encode,
            NotifyPurifierMode::decode,
        ));
        all_codecs.push(PacketCodec::new(
            &["Generic:Light"],
            SetSceneCode::encode,
            SetSceneCode::decode,
        ));

        all_codecs.push(packet!(
            &["Generic:Light"],
            SetDevicePower,
            SetDevicePower,
            0x33,
            0x01,
            on,
        ));

        Self {
            codec_by_sku: Mutex::new(HashMap::new()),
            all_codecs: all_codecs.into_iter().map(Arc::new).collect(),
        }
    }
}

pub trait DecodePacketParam {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]>;
    fn encode_param(&self, target: &mut Vec<u8>);
}

impl DecodePacketParam for u8 {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]> {
        *self = *data.first().ok_or_else(|| anyhow!("EOF"))?;
        Ok(&data[1..])
    }

    fn encode_param(&self, target: &mut Vec<u8>) {
        target.push(*self);
    }
}

impl DecodePacketParam for u16 {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]> {
        let lo = *data.first().ok_or_else(|| anyhow!("EOF"))?;
        let hi = *data.get(1).ok_or_else(|| anyhow!("EOF"))?;
        *self = ((hi as u16) << 8) | lo as u16;
        Ok(&data[2..])
    }

    fn encode_param(&self, target: &mut Vec<u8>) {
        let hi = (*self >> 8) as u8;
        let lo = (*self & 0xff) as u8;
        target.push(lo);
        target.push(hi);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SetHumidifierNightlightParams {
    pub on: bool,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub brightness: u8,
}

impl From<NotifyHumidifierNightlightParams> for SetHumidifierNightlightParams {
    fn from(val: NotifyHumidifierNightlightParams) -> Self {
        SetHumidifierNightlightParams {
            on: val.on,
            r: val.r,
            g: val.g,
            b: val.b,
            brightness: val.brightness,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct NotifyHumidifierNightlightParams {
    pub on: bool,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub brightness: u8,
}

/// Data is offset by 128 with increments of 1%,
/// so 0% is 128, 100% is 228%
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetHumidity(u8);

impl From<TargetHumidity> for u8 {
    fn from(val: TargetHumidity) -> Self {
        val.0
    }
}

impl DecodePacketParam for TargetHumidity {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]> {
        self.0.decode_param(data)
    }

    fn encode_param(&self, target: &mut Vec<u8>) {
        target.push(self.0);
    }
}

impl TargetHumidity {
    pub fn as_percent(&self) -> u8 {
        self.0 & 0x7f
    }

    pub fn into_inner(self) -> u8 {
        self.0
    }

    pub fn from_percent(percent: u8) -> Self {
        Self(percent + 128)
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SetHumidifierMode {
    pub mode: u8,
    pub param: u8,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyHumidifierMode {
    pub mode: u8,
    pub param: u8,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct HumidifierAutoMode {
    pub target_humidity: TargetHumidity,
}

impl HumidifierAutoMode {
    fn encode_feed(&self) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("the H7145 Auto target frame is only ever received");
    }

    fn decode_feed(data: &[u8]) -> anyhow::Result<GoveeBlePacket> {
        let data = feed_frame(data, &[0xaa, 0x05, 0x03])?;
        Ok(GoveeBlePacket::NotifyHumidifierAutoMode(Self {
            target_humidity: TargetHumidity(data[3]),
        }))
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyHumidifierWorkMode {
    pub mode: u8,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyHumidifierManualLevel {
    pub level: u8,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyNightlightOnOff {
    pub on: bool,
    pub brightness: u8,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyNightlightScene {
    pub scene: u8,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyWaterTank {
    pub flag: u8,
    pub unknown: u8,
}

impl NotifyWaterTank {
    fn encode(&self) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("NotifyWaterTank is only ever received");
    }

    fn decode(data: &[u8]) -> anyhow::Result<GoveeBlePacket> {
        let data = feed_frame(data, &[0xaa, 0x17])?;
        Ok(GoveeBlePacket::NotifyWaterTank(Self {
            flag: data[3],
            unknown: data[4],
        }))
    }
}

/// The water tank state reported in the 4th byte of the H7145 `aa 17` frame
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaterTank {
    Ok,
    NotPlaced,
    OutOfWater,
    Unknown(u8),
}

impl WaterTank {
    pub fn from_flag(flag: u8) -> Self {
        match flag {
            0x00 => Self::Ok,
            0x01 => Self::OutOfWater,
            0x20 => Self::NotPlaced,
            other => Self::Unknown(other),
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }

    pub fn label(&self) -> String {
        match self {
            Self::Ok => "OK".to_string(),
            Self::NotPlaced => "Tank Not Placed".to_string(),
            Self::OutOfWater => "Out of Water".to_string(),
            Self::Unknown(flag) => format!("Unknown 0x{flag:02X}"),
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyWaterBucket {
    pub flag: u8,
}

impl NotifyWaterBucket {
    fn encode(&self) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("NotifyWaterBucket is only ever received");
    }

    fn decode(data: &[u8]) -> anyhow::Result<GoveeBlePacket> {
        anyhow::ensure!(data.len() == 20, "expected a 20 byte frame");
        anyhow::ensure!(data[0] == 0xaa && data[1] == 0x17, "not an aa 17 frame");
        Ok(GoveeBlePacket::NotifyWaterBucket(Self { flag: data[5] }))
    }
}

/// The water bucket state reported in the H7151/H7152 `aa 17` frame
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaterBucket {
    Ok,
    NotPlaced,
    Unknown(u8),
}

impl WaterBucket {
    pub fn from_flag(flag: u8) -> Self {
        match flag {
            0x00 => Self::Ok,
            0x01 => Self::NotPlaced,
            other => Self::Unknown(other),
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }

    pub fn label(&self) -> String {
        match self {
            Self::Ok => "OK".to_string(),
            Self::NotPlaced => "Bucket Not Placed".to_string(),
            Self::Unknown(flag) => format!("Unknown 0x{flag:02X}"),
        }
    }
}

/// An air purifier's confirmation of its work mode and gear level
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyPurifierMode {
    pub mode: u8,
    pub param: u8,
}

impl NotifyPurifierMode {
    fn encode(&self) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("NotifyPurifierMode is only ever received");
    }

    fn decode(data: &[u8]) -> anyhow::Result<GoveeBlePacket> {
        let data = feed_frame(data, &[0x3a, 0x05])?;
        Ok(GoveeBlePacket::NotifyPurifierMode(Self {
            mode: data[2],
            param: data[3],
        }))
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SetSceneCode {
    code: u16,
    scence_param: String,
}

impl SetSceneCode {
    pub fn new(code: u16, scence_param: String) -> Self {
        Self { code, scence_param }
    }

    /// For reference, see:
    /// <https://github.com/egold555/Govee-Reverse-Engineering/issues/11#issuecomment-2565692233>
    /// <https://github.com/AlgoClaw/Govee/blob/main/decoded/explanation>
    fn encode(&self) -> anyhow::Result<Vec<u8>> {
        let bytes = data_encoding::BASE64.decode(self.scence_param.as_bytes())?;

        let mut data = vec![0xa3, 0x00, 0x01, 0x00 /* line count */, 0x02];
        let mut num_lines = 0u8;
        let mut last_line_marker = 1;

        for b in bytes {
            if data.len().is_multiple_of(19) {
                num_lines += 1;

                data.push(0xa3);
                last_line_marker = data.len();

                data.push(num_lines);
            }

            data.push(b);
        }
        // The last line uses 0xff as the indicator, rather than its line number
        data[last_line_marker] = 0xff;
        // back-patch the number of lines into the packet
        data[3] = num_lines + 1;

        // Now apply padding and checksums
        let mut padded = vec![];
        for chunk in data.chunks(19) {
            let mut padded_chunk = chunk.to_vec();
            padded_chunk = finish(padded_chunk);
            padded.append(&mut padded_chunk);
        }

        // and finally encode the scene code as the final packet "line"
        let hi = (self.code >> 8) as u8;
        let lo = (self.code & 0xff) as u8;
        padded.append(&mut finish(vec![0x33, 0x05, 0x04, lo, hi]));
        Ok(padded)
    }

    fn decode(_data: &[u8]) -> anyhow::Result<GoveeBlePacket> {
        anyhow::bail!("SetSceneCode::decode is not implemented");
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SetDevicePower {
    pub on: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoveeBlePacket {
    Generic(HexBytes),
    #[allow(unused)] // can remove if/when SetSceneCode::decode has an impl
    SetSceneCode(SetSceneCode),
    SetDevicePower(SetDevicePower),
    SetHumidifierNightlight(SetHumidifierNightlightParams),
    NotifyHumidifierMode(NotifyHumidifierMode),
    SetHumidifierMode(SetHumidifierMode),
    NotifyHumidifierAutoMode(HumidifierAutoMode),
    NotifyHumidifierNightlight(NotifyHumidifierNightlightParams),
    NotifyHumidifierWorkMode(NotifyHumidifierWorkMode),
    NotifyHumidifierManualLevel(NotifyHumidifierManualLevel),
    NotifyNightlightOnOff(NotifyNightlightOnOff),
    NotifyNightlightScene(NotifyNightlightScene),
    NotifyWaterTank(NotifyWaterTank),
    NotifyWaterBucket(NotifyWaterBucket),
    NotifyPurifierMode(NotifyPurifierMode),
}

#[derive(Debug)]
pub struct Base64HexBytes(HexBytes);

impl Base64HexBytes {
    pub fn decode_for_sku(&self, sku: &str) -> GoveeBlePacket {
        MGR.decode_for_sku(sku, &self.0 .0)
    }

    pub fn encode_for_sku<T: 'static>(sku: &str, value: &T) -> anyhow::Result<Self> {
        MGR.encode_for_sku(sku, value)
            .map(|bytes| Base64HexBytes(HexBytes(bytes)))
    }

    pub fn base64(&self) -> Vec<String> {
        let mut result = vec![];
        for chunk in self.0 .0.chunks(20) {
            result.push(data_encoding::BASE64.encode(chunk));
        }
        result
    }

    pub fn with_bytes(bytes: Vec<u8>) -> Self {
        Self(HexBytes(finish(bytes)))
    }
}

impl<'de> Deserialize<'de> for Base64HexBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, <D as Deserializer<'de>>::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error as _;
        let encoded = String::deserialize(deserializer)?;
        let decoded = data_encoding::BASE64
            .decode(encoded.as_ref())
            .map_err(|e| D::Error::custom(format!("{e:#}")))?;
        Ok(Self(HexBytes(decoded)))
    }
}

/// Check a 20 byte IoT feed frame: its prefix and its XOR checksum
fn feed_frame<'a>(data: &'a [u8], prefix: &[u8]) -> anyhow::Result<&'a [u8]> {
    anyhow::ensure!(data.len() == 20, "expected a 20 byte frame");
    anyhow::ensure!(data.starts_with(prefix), "expected prefix {prefix:02x?}");
    anyhow::ensure!(calculate_checksum(&data[..19]) == data[19], "bad checksum");
    Ok(data)
}

fn calculate_checksum(data: &[u8]) -> u8 {
    let mut checksum: u8 = 0;
    for &b in data {
        checksum ^= b;
    }
    checksum
}

fn finish(mut data: Vec<u8>) -> Vec<u8> {
    let checksum = calculate_checksum(&data);
    data.resize(19, 0);
    data.push(checksum);
    data
}

impl DecodePacketParam for bool {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]> {
        let mut byte = 0u8;
        let remain = byte.decode_param(data)?;
        *self = itob(&byte);
        Ok(remain)
    }

    fn encode_param(&self, target: &mut Vec<u8>) {
        target.push(btoi(*self));
    }
}

fn btoi(on: bool) -> u8 {
    if on {
        1
    } else {
        0
    }
}

fn itob(i: &u8) -> bool {
    *i != 0
}

impl GoveeBlePacket {}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn packet_manager() {
        assert_eq!(
            MGR.decode_for_sku(
                "H7160",
                &[0x33, 0x05, 0x01, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 23]
            ),
            GoveeBlePacket::SetHumidifierMode(SetHumidifierMode {
                mode: 1,
                param: 0x20
            })
        );

        assert_eq!(
            MGR.encode_for_sku(
                "H7160",
                &SetHumidifierMode {
                    mode: 1,
                    param: 0x20
                }
            )
            .unwrap(),
            vec![0x33, 0x05, 0x01, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 23]
        );
    }

    fn round_trip<T: 'static + std::fmt::Debug>(sku: &str, value: &T, expect: GoveeBlePacket) {
        let bytes = Base64HexBytes::encode_for_sku(sku, value).unwrap();
        let decoded = bytes.decode_for_sku(sku);
        assert_eq!(decoded, expect);
    }

    #[test]
    fn basic_round_trip() {
        round_trip(
            "Generic:Light",
            &SetDevicePower { on: true },
            GoveeBlePacket::SetDevicePower(SetDevicePower { on: true }),
        );
        round_trip(
            "H7160",
            &SetHumidifierNightlightParams {
                on: true,
                r: 255,
                g: 69,
                b: 42,
                brightness: 100,
            },
            GoveeBlePacket::SetHumidifierNightlight(SetHumidifierNightlightParams {
                on: true,
                r: 255,
                g: 69,
                b: 42,
                brightness: 100,
            }),
        );
    }

    /// Parse a space separated hex frame, as captured from the IoT feed
    fn frame(hex: &str) -> Vec<u8> {
        hex.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    #[test]
    fn h7145_frames() {
        let cases = [
            (
                "aa 05 03 3c 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 90",
                GoveeBlePacket::NotifyHumidifierAutoMode(HumidifierAutoMode {
                    target_humidity: TargetHumidity(0x3c),
                }),
            ),
            (
                "aa 05 00 03 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 ac",
                GoveeBlePacket::NotifyHumidifierWorkMode(NotifyHumidifierWorkMode { mode: 3 }),
            ),
            (
                "aa 05 01 06 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 a8",
                GoveeBlePacket::NotifyHumidifierManualLevel(NotifyHumidifierManualLevel {
                    level: 6,
                }),
            ),
            (
                "aa 1b 01 01 32 00 00 00 00 00 00 00 00 00 00 00 00 00 00 83",
                GoveeBlePacket::NotifyNightlightOnOff(NotifyNightlightOnOff {
                    on: true,
                    brightness: 50,
                }),
            ),
            (
                "aa 1b 01 00 32 00 00 00 00 00 00 00 00 00 00 00 00 00 00 82",
                GoveeBlePacket::NotifyNightlightOnOff(NotifyNightlightOnOff {
                    on: false,
                    brightness: 50,
                }),
            ),
            (
                "aa 1b 05 13 00 05 00 00 00 00 00 00 00 00 00 00 00 00 00 a2",
                GoveeBlePacket::NotifyNightlightScene(NotifyNightlightScene { scene: 5 }),
            ),
            (
                "aa 17 00 20 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9c",
                GoveeBlePacket::NotifyWaterTank(NotifyWaterTank {
                    flag: 0x20,
                    unknown: 1,
                }),
            ),
            (
                "aa 17 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                GoveeBlePacket::NotifyWaterTank(NotifyWaterTank {
                    flag: 0x01,
                    unknown: 0,
                }),
            ),
        ];
        for sku in H7145_FEED_SKUS {
            for (hex, expect) in &cases {
                assert_eq!(&MGR.decode_for_sku(sku, &frame(hex)), expect, "{sku} {hex}");
            }

            let target = MGR.decode_for_sku(
                sku,
                &frame("aa 05 03 48 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 e4"),
            );
            match target {
                GoveeBlePacket::NotifyHumidifierAutoMode(m) => {
                    assert_eq!(m.target_humidity.as_percent(), 72, "{sku}")
                }
                other => panic!("{sku}: unexpected {other:?}"),
            }

            // Command echoes, the custom program and unknown frames stay generic
            for hex in [
                "3a 1b 05 13 00 02 00 00 00 00 00 00 00 00 00 00 00 00 00 35",
                "3a 05 03 50 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 6c",
                "aa 05 02 00 08 00 3c 00 00 05 00 3c 00 00 01 ff ff ff ff a1",
                "aa 12 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 b8",
            ] {
                assert!(
                    matches!(
                        MGR.decode_for_sku(sku, &frame(hex)),
                        GoveeBlePacket::Generic(_)
                    ),
                    "{sku} {hex}"
                );
            }
        }
    }

    /// The kinds of frame an H7148 sent on 2026-11-30, written out by hand
    /// with made-up payloads where they carry nothing we decode: target 50
    /// in Auto, the Sleep scene, night light on, tank OK and pulled. Its
    /// extra frames (`ac 00`, `aa 26`, `aa 27`, `aa 08`) stay generic.
    #[test]
    fn h7148_status_packet() {
        let cases = [
            (
                "aa 05 03 32 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9e",
                GoveeBlePacket::NotifyHumidifierAutoMode(HumidifierAutoMode {
                    target_humidity: TargetHumidity(0x32),
                }),
            ),
            (
                "aa 05 00 03 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 ac",
                GoveeBlePacket::NotifyHumidifierWorkMode(NotifyHumidifierWorkMode { mode: 3 }),
            ),
            (
                "aa 05 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 af",
                GoveeBlePacket::NotifyHumidifierManualLevel(NotifyHumidifierManualLevel {
                    level: 1,
                }),
            ),
            (
                "aa 1b 05 13 00 05 00 00 00 00 00 00 00 00 00 00 00 00 00 a2",
                GoveeBlePacket::NotifyNightlightScene(NotifyNightlightScene { scene: 5 }),
            ),
            (
                "aa 1b 01 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 b0",
                GoveeBlePacket::NotifyNightlightOnOff(NotifyNightlightOnOff {
                    on: true,
                    brightness: 1,
                }),
            ),
            (
                "aa 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                GoveeBlePacket::NotifyWaterTank(NotifyWaterTank {
                    flag: 0x00,
                    unknown: 0,
                }),
            ),
            (
                "aa 17 00 20 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9d",
                GoveeBlePacket::NotifyWaterTank(NotifyWaterTank {
                    flag: 0x20,
                    unknown: 0,
                }),
            ),
        ];
        for (hex, expect) in cases {
            assert_eq!(MGR.decode_for_sku("H7148", &frame(hex)), expect, "{hex}");
        }
        for hex in [
            "3a 05 03 37 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 0b",
            "3a 1b 05 13 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 36",
            "ac 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 ac",
            "aa 26 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 8c",
            "aa 27 01 48 30 00 00 00 00 00 00 00 00 00 00 00 00 00 00 f4",
            "aa 08 01 02 03 00 00 00 00 00 00 00 00 00 00 00 00 00 00 a2",
        ] {
            assert!(
                matches!(
                    MGR.decode_for_sku("H7148", &frame(hex)),
                    GoveeBlePacket::Generic(_)
                ),
                "{hex}"
            );
        }
    }

    /// Frames as two other H7148 units (same firmware) sent them on
    /// 2026-11-30, both off: the target frame carries an extra 01 after
    /// the target, and the tank frame has 01 in its 3rd byte. Checksums
    /// worked out for these bytes.
    #[test]
    fn h7148_frames_with_extra_bytes() {
        let tank = |flag| GoveeBlePacket::NotifyWaterTank(NotifyWaterTank { flag, unknown: 0 });
        let cases = [
            (
                "aa 05 03 32 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9f",
                GoveeBlePacket::NotifyHumidifierAutoMode(HumidifierAutoMode {
                    target_humidity: TargetHumidity(0x32),
                }),
            ),
            // Not seen; any later byte is ignored the same way
            (
                "aa 05 03 32 01 00 00 07 00 00 00 00 00 00 00 00 00 00 00 98",
                GoveeBlePacket::NotifyHumidifierAutoMode(HumidifierAutoMode {
                    target_humidity: TargetHumidity(0x32),
                }),
            ),
            (
                "aa 17 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                tank(0x00),
            ),
            (
                "aa 17 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                tank(0x01),
            ),
            (
                "aa 1b 01 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 b1",
                GoveeBlePacket::NotifyNightlightOnOff(NotifyNightlightOnOff {
                    on: false,
                    brightness: 1,
                }),
            ),
            (
                "aa 1b 01 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 b0",
                GoveeBlePacket::NotifyNightlightOnOff(NotifyNightlightOnOff {
                    on: true,
                    brightness: 1,
                }),
            ),
            (
                "aa 1b 05 13 00 05 00 00 00 00 00 00 00 00 00 00 00 00 00 a2",
                GoveeBlePacket::NotifyNightlightScene(NotifyNightlightScene { scene: 5 }),
            ),
        ];
        for sku in H7145_FEED_SKUS {
            for (hex, expect) in &cases {
                let data = frame(hex);
                assert_eq!(
                    data[..19].iter().fold(0u8, |a, b| a ^ b),
                    data[19],
                    "checksum {hex}"
                );
                assert_eq!(&MGR.decode_for_sku(sku, &data), expect, "{sku} {hex}");
            }
            match MGR.decode_for_sku(sku, &frame(cases[0].0)) {
                GoveeBlePacket::NotifyHumidifierAutoMode(m) => {
                    assert_eq!(m.target_humidity.as_percent(), 50, "{sku}")
                }
                other => panic!("{sku}: unexpected {other:?}"),
            }
            assert_eq!(WaterTank::from_flag(0x01).label(), "Out of Water", "{sku}");

            // A bad checksum, a short frame or a command echo stays generic
            for hex in [
                "aa 05 03 32 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9e",
                "aa 17 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                "aa 05 03 32 01",
                "aa 17 01 01",
                "3a 05 03 32 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 0f",
                "3a 17 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 2d",
            ] {
                assert!(
                    matches!(
                        MGR.decode_for_sku(sku, &frame(hex)),
                        GoveeBlePacket::Generic(_)
                    ),
                    "{sku} {hex}"
                );
            }
            // No set codec for the target, so control stays on the Platform API
            assert!(MGR
                .encode_for_sku(sku, &HumidifierAutoMode::default())
                .is_err());
        }

        // The H7160 keeps its strict layout: extra bytes are not a target
        assert!(matches!(
            MGR.decode_for_sku(
                "H7160",
                &frame("aa 05 03 32 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9f")
            ),
            GoveeBlePacket::Generic(_)
        ));
        assert_eq!(
            MGR.decode_for_sku(
                "H7160",
                &frame("aa 05 03 32 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9e")
            ),
            GoveeBlePacket::NotifyHumidifierAutoMode(HumidifierAutoMode {
                target_humidity: TargetHumidity(0x32),
            })
        );

        // The dehumidifiers' `aa 17 01` frames are buckets, never a water tank
        for sku in WATER_BUCKET_SKUS {
            for (hex, flag) in [
                (
                    "aa 17 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                    0x00,
                ),
                (
                    "aa 17 01 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                    0x01,
                ),
            ] {
                assert_eq!(
                    MGR.decode_for_sku(sku, &frame(hex)),
                    GoveeBlePacket::NotifyWaterBucket(NotifyWaterBucket { flag }),
                    "{sku} {hex}"
                );
            }
        }
    }

    #[test]
    fn h7145_codecs_do_not_reach_other_skus() {
        // The H7160 nightlight layout is different; the H7145 frames
        // must not decode as the H7145 packets for it
        assert!(!matches!(
            MGR.decode_for_sku(
                "H7160",
                &frame("aa 1b 05 13 00 05 00 00 00 00 00 00 00 00 00 00 00 00 00 a2")
            ),
            GoveeBlePacket::NotifyNightlightScene(_)
        ));
        assert!(matches!(
            MGR.decode_for_sku(
                "H7160",
                &frame("aa 17 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bc")
            ),
            GoveeBlePacket::Generic(_)
        ));
        // No set codecs for the H7145 layout, so control stays on the
        // Platform API
        for sku in H7145_FEED_SKUS {
            assert!(MGR
                .encode_for_sku(sku, &SetHumidifierMode { mode: 1, param: 1 })
                .is_err());
            assert!(MGR
                .encode_for_sku(sku, &SetHumidifierNightlightParams::default())
                .is_err());
        }
    }

    #[test]
    fn water_tank_labels() {
        assert_eq!(WaterTank::from_flag(0x00), WaterTank::Ok);
        assert_eq!(WaterTank::from_flag(0x20), WaterTank::NotPlaced);
        assert_eq!(WaterTank::from_flag(0x01), WaterTank::OutOfWater);
        assert_eq!(WaterTank::from_flag(0x00).label(), "OK");
        assert_eq!(WaterTank::from_flag(0x20).label(), "Tank Not Placed");
        assert_eq!(WaterTank::from_flag(0x01).label(), "Out of Water");
        assert_eq!(WaterTank::from_flag(0x42).label(), "Unknown 0x42");
        assert!(WaterTank::Ok.is_ok());
        assert!(!WaterTank::Unknown(0x42).is_ok());
    }

    /// Frames as an H7152 and an H7151 sent them, with made-up checksums
    /// worked out for these bytes. Only the 6th byte is the bucket.
    #[test]
    fn water_bucket_frames() {
        let bucket = |flag| GoveeBlePacket::NotifyWaterBucket(NotifyWaterBucket { flag });
        let cases = [
            // H7152: normal
            (
                "H7152",
                "aa 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                bucket(0x00),
            ),
            // H7152: bucket pulled
            (
                "H7152",
                "aa 17 00 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                bucket(0x01),
            ),
            // H7152: idling in Auto with humidity rising; not the bucket
            (
                "H7152",
                "aa 17 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                bucket(0x00),
            ),
            // H7151: the 3rd byte is always 01, the 7th toggles
            (
                "H7151",
                "aa 17 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                bucket(0x00),
            ),
            (
                "H7151",
                "aa 17 01 00 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                bucket(0x00),
            ),
            (
                "H7151",
                "aa 17 01 00 01 00 01 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                bucket(0x00),
            ),
        ];
        for (sku, hex, expect) in cases {
            let data = frame(hex);
            assert_eq!(
                data[..19].iter().fold(0u8, |a, b| a ^ b),
                data[19],
                "checksum {hex}"
            );
            assert_eq!(MGR.decode_for_sku(sku, &data), expect, "{sku} {hex}");
        }

        // Other frames from these models stay generic
        for sku in WATER_BUCKET_SKUS {
            for hex in [
                "aa 05 00 03 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 ac",
                "3a 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 2d",
                "aa 17 00 00 00",
            ] {
                assert!(
                    matches!(
                        MGR.decode_for_sku(sku, &frame(hex)),
                        GoveeBlePacket::Generic(_)
                    ),
                    "{sku} {hex}"
                );
            }
            // No set codec, so control stays on the Platform API
            assert!(MGR
                .encode_for_sku(sku, &NotifyWaterBucket::default())
                .is_err());
        }

        // The humidifiers keep their water tank decoding: the 6th byte
        // is not a bucket for them, only the 4th byte counts
        for sku in H7145_FEED_SKUS {
            assert_eq!(
                MGR.decode_for_sku(
                    sku,
                    &frame("aa 17 00 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 bc")
                ),
                GoveeBlePacket::NotifyWaterTank(NotifyWaterTank {
                    flag: 0x00,
                    unknown: 0,
                })
            );
            assert!(matches!(
                MGR.decode_for_sku(
                    sku,
                    &frame("aa 17 00 20 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9d")
                ),
                GoveeBlePacket::NotifyWaterTank(_)
            ));
        }
    }

    #[test]
    fn water_bucket_labels() {
        assert_eq!(WaterBucket::from_flag(0x00), WaterBucket::Ok);
        assert_eq!(WaterBucket::from_flag(0x01), WaterBucket::NotPlaced);
        assert_eq!(WaterBucket::from_flag(0x00).label(), "OK");
        assert_eq!(WaterBucket::from_flag(0x01).label(), "Bucket Not Placed");
        assert_eq!(WaterBucket::from_flag(0x42).label(), "Unknown 0x42");
        assert!(WaterBucket::Ok.is_ok());
        assert!(!WaterBucket::NotPlaced.is_ok());
        assert!(!WaterBucket::Unknown(0x42).is_ok());
    }

    /// The `3a 05 MM VV` frames an H7123 sent as each mode was chosen
    #[test]
    fn purifier_mode_frames() {
        let mode =
            |mode, param| GoveeBlePacket::NotifyPurifierMode(NotifyPurifierMode { mode, param });
        let cases = [
            // gear Medium, High and Low
            (
                "3a 05 01 02 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3c",
                mode(1, 2),
            ),
            (
                "3a 05 01 03 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3d",
                mode(1, 3),
            ),
            (
                "3a 05 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3f",
                mode(1, 1),
            ),
            // Auto, which also sends a byte of unknown meaning
            (
                "3a 05 03 00 00 14 00 00 00 00 00 00 00 00 00 00 00 00 00 28",
                mode(3, 0),
            ),
            // Sleep
            (
                "3a 05 05 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3a",
                mode(5, 0),
            ),
        ];
        for sku in PURIFIER_ECHO_SKUS {
            for (hex, expect) in &cases {
                let data = frame(hex);
                assert_eq!(
                    data[..19].iter().fold(0u8, |a, b| a ^ b),
                    data[19],
                    "checksum {hex}"
                );
                assert_eq!(&MGR.decode_for_sku(sku, &data), expect, "{sku} {hex}");
            }

            // Frames that are not intact, or not these, stay generic
            for hex in [
                // the gear Medium frame with a wrong checksum
                "3a 05 01 02 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3d",
                // too short, and too long
                "3a 05 01 02",
                "3a 05 01 02 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3c",
                // other `3a` frames
                "3a 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 2d",
                // the purifier is not asked for status, and its `aa` frames
                // are not decoded
                "aa 05 03 3c 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 90",
                "aa 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
            ] {
                assert!(
                    matches!(
                        MGR.decode_for_sku(sku, &frame(hex)),
                        GoveeBlePacket::Generic(_)
                    ),
                    "{sku} {hex}"
                );
            }

            // No set codec, so control stays on the Platform API
            assert!(MGR
                .encode_for_sku(sku, &NotifyPurifierMode::default())
                .is_err());
            assert!(MGR
                .encode_for_sku(sku, &SetHumidifierMode { mode: 1, param: 1 })
                .is_err());
        }
    }

    #[test]
    fn purifier_mode_codec_does_not_reach_other_skus() {
        // Every other model keeps treating `3a` frames as ignorable echoes
        for sku in H7145_FEED_SKUS
            .iter()
            .chain(WATER_BUCKET_SKUS)
            .chain(["H7160", "H7126", "H7141"].iter())
        {
            for hex in [
                "3a 05 01 02 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3c",
                "3a 05 03 00 00 14 00 00 00 00 00 00 00 00 00 00 00 00 00 28",
            ] {
                assert!(
                    matches!(
                        MGR.decode_for_sku(sku, &frame(hex)),
                        GoveeBlePacket::Generic(_)
                    ),
                    "{sku} {hex}"
                );
            }
        }
    }

    #[test]
    fn scene_command() {
        const FOREST_SCENCE_PARAM: &str = "AyYAAQAKAgH/GQG0CgoCyBQF//8AAP//////AP//lP8AFAGWAAAAACMAAg8FAgH/FAH7AAAB+goEBP8AtP8AR///4/8AAAAAAAAAABoAAAABAgH/BQHIFBQC7hQBAP8AAAAAAAAAAA==";
        const FOREST_SCENE_CODE: u16 = 212;

        let command = SetSceneCode::new(FOREST_SCENE_CODE, FOREST_SCENCE_PARAM.to_string());

        let padded = command.encode().unwrap();

        println!("data is:");
        let mut hex = String::new();
        for (idx, b) in padded.iter().enumerate() {
            if idx % 20 == 0 && !hex.is_empty() {
                hex.push('\n');
            } else if !hex.is_empty() {
                hex.push(' ');
            }
            hex.push_str(&format!("{b:02x}"));
        }
        println!("{hex}");

        k9::snapshot!(
            hex,
            "
a3 00 01 07 02 03 26 00 01 00 0a 02 01 ff 19 01 b4 0a 0a d9
a3 01 02 c8 14 05 ff ff 00 00 ff ff ff ff ff 00 ff ff 94 12
a3 02 ff 00 14 01 96 00 00 00 00 23 00 02 0f 05 02 01 ff 0a
a3 03 14 01 fb 00 00 01 fa 0a 04 04 ff 00 b4 ff 00 47 ff b3
a3 04 ff e3 ff 00 00 00 00 00 00 00 00 1a 00 00 00 01 02 5d
a3 05 01 ff 05 01 c8 14 14 02 ee 14 01 00 ff 00 00 00 00 92
a3 ff 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 5c
33 05 04 d4 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 e6
"
        );
    }
}
