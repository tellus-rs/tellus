//! Encoding and decoding of message payloads on the wire: [Codec] is what
//! [EndpointConfig::codec](crate::cluster::EndpointConfig::codec) takes, the default is
//! [Codec::Postcard]. Every node of a cluster uses the same codec: its [name](Codec::name) is
//! carried in every handshake, and a peer naming another one is refused.

use crate::cbor;
#[cfg(feature = "metrics")]
use crate::metric::{DeadLetter, DeadLetterReason};
use serde::{Serialize, de::DeserializeOwned};
use std::error::Error;
use thiserror::Error as ThisError;

/// The wire format of message payloads, the same on every node of a cluster.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum Codec {
    /// The postcard wire format, the default.
    #[default]
    Postcard,

    /// The CBOR wire format, which writes the name of every named field and every enum variant
    /// into the payload. A shape changed without a bump of
    /// [VERSION](crate::cluster::Schema::VERSION) hence decodes correctly or fails to decode in
    /// more cases than under postcard, which decodes some of them wrong. Every change to a shape
    /// still bumps the version, see docs/cluster.md, "Rolling upgrades". The names make a payload
    /// of small values larger, 2 to 6 times its postcard size for the messages listed there. Every
    /// node of a cluster uses the same codec, so switching to CBOR or back takes a restart of the
    /// whole cluster.
    Cbor,
}

impl Codec {
    /// The name of this codec's format, carried in every handshake: a peer naming another codec
    /// is refused, since its payloads would not decode here. It is the codec's configuration key,
    /// e.g. `"postcard"`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Postcard => "postcard",
            Self::Cbor => "cbor",
        }
    }

    /// Encode a message into payload bytes.
    ///
    /// # Errors
    /// Fails if the message cannot be serialized in this codec's format.
    pub fn encode<T>(self, message: &T) -> Result<Vec<u8>, CodecError>
    where
        T: Serialize + ?Sized,
    {
        match self {
            Self::Postcard => postcard::to_stdvec(message).map_err(CodecError::make_encoding),

            Self::Cbor => {
                let mut payload = Vec::new();
                ciborium::into_writer(message, &mut payload).map_err(CodecError::make_encoding)?;
                Ok(payload)
            }
        }
    }

    /// Decode one message of type `T` from the payload.
    ///
    /// # Errors
    /// Fails if the payload is not exactly one message of type `T` in this codec's format.
    pub fn decode<T>(self, payload: &[u8]) -> Result<T, CodecError>
    where
        T: DeserializeOwned,
    {
        let (message, rest) = match self {
            Self::Postcard => {
                postcard::take_from_bytes(payload).map_err(CodecError::make_decoding)?
            }

            Self::Cbor => cbor::take_from_bytes(payload).map_err(CodecError::make_decoding)?,
        };
        if rest.is_empty() {
            Ok(message)
        } else {
            Err(CodecError::make_decoding("trailing payload bytes"))
        }
    }
}

/// A message payload which cannot be encoded or decoded, naming which of the two failed.
#[derive(Debug, ThisError)]
pub enum CodecError {
    /// A message which cannot be encoded into payload bytes.
    #[error("cannot encode message")]
    Encode(#[source] Box<dyn Error + Send + Sync>),

    /// Payload bytes which cannot be decoded into a message.
    #[error("cannot decode message")]
    Decode(#[source] Box<dyn Error + Send + Sync>),
}

impl CodecError {
    /// Wrap any error as a decoding failure.
    pub fn make_decoding<E>(error: E) -> Self
    where
        E: Into<Box<dyn Error + Send + Sync>>,
    {
        Self::Decode(error.into())
    }

    pub(crate) fn make_encoding<E>(error: E) -> Self
    where
        E: Into<Box<dyn Error + Send + Sync>>,
    {
        Self::Encode(error.into())
    }
}

#[cfg(feature = "metrics")]
impl DeadLetterReason for CodecError {
    fn dead_letter_reason(&self) -> DeadLetter {
        DeadLetter::NotEncodable
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        cbor::{
            SCRATCH_LEN,
            shapes::{Flattened, InternallyTagged, Untagged},
        },
        cluster::codec::{Codec, CodecError},
    };
    use serde::{
        Deserialize, Deserializer, Serialize, Serializer,
        de::{self, DeserializeOwned, Visitor},
        ser,
    };
    use serde_json::Value;
    use std::{
        assert_matches,
        collections::BTreeMap,
        error::Error,
        fmt::{self, Debug, Formatter},
        io,
        net::SocketAddr,
    };
    use uuid::Uuid;

    /// The pinned postcard bytes of [sample], as a peer of an earlier build sends them.
    const POSTCARD_SAMPLE_PAYLOAD: &[u8] = &[
        128, 2, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22,
        23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45,
        46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68,
        69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91,
        92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111,
        112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 129,
        130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147,
        148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162, 163, 164, 165,
        166, 167, 168, 169, 170, 171, 172, 173, 174, 175, 176, 177, 178, 179, 180, 181, 182, 183,
        184, 185, 186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 196, 197, 198, 199, 200, 201,
        202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212, 213, 214, 215, 216, 217, 218, 219,
        220, 221, 222, 223, 224, 225, 226, 227, 228, 229, 230, 231, 232, 233, 234, 235, 236, 237,
        238, 239, 240, 241, 242, 243, 244, 245, 246, 247, 248, 249, 250, 251, 252, 253, 254, 255,
        7, 103, 114, 195, 188, 195, 159, 101, 1, 172, 2, 0, 13, 0, 0, 0, 0, 0, 0, 248, 191, 2, 206,
        187, 255, 215, 4, 0, 127, 0, 0, 1, 248, 19, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        1, 249, 19, 16, 1, 35, 69, 103, 137, 171, 205, 239, 254, 220, 186, 152, 118, 84, 50, 16, 4,
        0, 1, 1, 2, 7, 5, 115, 101, 118, 101, 110, 3, 1, 1, 1, 255, 255, 255, 255, 15, 2, 1, 97, 1,
        1, 98, 255, 255, 255, 255, 15,
    ];

    /// The pinned CBOR bytes of [sample], as a peer of an earlier build sends them.
    const CBOR_SAMPLE_PAYLOAD: &[u8] = &[
        174, 103, 112, 97, 121, 108, 111, 97, 100, 153, 1, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11,
        12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 24, 24, 25, 24, 26, 24, 27, 24, 28, 24,
        29, 24, 30, 24, 31, 24, 32, 24, 33, 24, 34, 24, 35, 24, 36, 24, 37, 24, 38, 24, 39, 24, 40,
        24, 41, 24, 42, 24, 43, 24, 44, 24, 45, 24, 46, 24, 47, 24, 48, 24, 49, 24, 50, 24, 51, 24,
        52, 24, 53, 24, 54, 24, 55, 24, 56, 24, 57, 24, 58, 24, 59, 24, 60, 24, 61, 24, 62, 24, 63,
        24, 64, 24, 65, 24, 66, 24, 67, 24, 68, 24, 69, 24, 70, 24, 71, 24, 72, 24, 73, 24, 74, 24,
        75, 24, 76, 24, 77, 24, 78, 24, 79, 24, 80, 24, 81, 24, 82, 24, 83, 24, 84, 24, 85, 24, 86,
        24, 87, 24, 88, 24, 89, 24, 90, 24, 91, 24, 92, 24, 93, 24, 94, 24, 95, 24, 96, 24, 97, 24,
        98, 24, 99, 24, 100, 24, 101, 24, 102, 24, 103, 24, 104, 24, 105, 24, 106, 24, 107, 24,
        108, 24, 109, 24, 110, 24, 111, 24, 112, 24, 113, 24, 114, 24, 115, 24, 116, 24, 117, 24,
        118, 24, 119, 24, 120, 24, 121, 24, 122, 24, 123, 24, 124, 24, 125, 24, 126, 24, 127, 24,
        128, 24, 129, 24, 130, 24, 131, 24, 132, 24, 133, 24, 134, 24, 135, 24, 136, 24, 137, 24,
        138, 24, 139, 24, 140, 24, 141, 24, 142, 24, 143, 24, 144, 24, 145, 24, 146, 24, 147, 24,
        148, 24, 149, 24, 150, 24, 151, 24, 152, 24, 153, 24, 154, 24, 155, 24, 156, 24, 157, 24,
        158, 24, 159, 24, 160, 24, 161, 24, 162, 24, 163, 24, 164, 24, 165, 24, 166, 24, 167, 24,
        168, 24, 169, 24, 170, 24, 171, 24, 172, 24, 173, 24, 174, 24, 175, 24, 176, 24, 177, 24,
        178, 24, 179, 24, 180, 24, 181, 24, 182, 24, 183, 24, 184, 24, 185, 24, 186, 24, 187, 24,
        188, 24, 189, 24, 190, 24, 191, 24, 192, 24, 193, 24, 194, 24, 195, 24, 196, 24, 197, 24,
        198, 24, 199, 24, 200, 24, 201, 24, 202, 24, 203, 24, 204, 24, 205, 24, 206, 24, 207, 24,
        208, 24, 209, 24, 210, 24, 211, 24, 212, 24, 213, 24, 214, 24, 215, 24, 216, 24, 217, 24,
        218, 24, 219, 24, 220, 24, 221, 24, 222, 24, 223, 24, 224, 24, 225, 24, 226, 24, 227, 24,
        228, 24, 229, 24, 230, 24, 231, 24, 232, 24, 233, 24, 234, 24, 235, 24, 236, 24, 237, 24,
        238, 24, 239, 24, 240, 24, 241, 24, 242, 24, 243, 24, 244, 24, 245, 24, 246, 24, 247, 24,
        248, 24, 249, 24, 250, 24, 251, 24, 252, 24, 253, 24, 254, 24, 255, 100, 116, 101, 120,
        116, 103, 103, 114, 195, 188, 195, 159, 101, 100, 115, 111, 109, 101, 25, 1, 44, 100, 110,
        111, 110, 101, 246, 102, 115, 105, 103, 110, 101, 100, 38, 101, 102, 108, 111, 97, 116,
        249, 190, 0, 102, 108, 101, 116, 116, 101, 114, 98, 206, 187, 100, 117, 110, 105, 116, 246,
        100, 112, 97, 105, 114, 130, 24, 255, 57, 1, 43, 98, 118, 52, 161, 98, 86, 52, 130, 132,
        24, 127, 0, 0, 1, 25, 9, 248, 98, 118, 54, 161, 98, 86, 54, 130, 144, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 1, 25, 9, 249, 98, 105, 100, 80, 1, 35, 69, 103, 137, 171, 205,
        239, 254, 220, 186, 152, 118, 84, 50, 16, 102, 115, 104, 97, 112, 101, 115, 132, 100, 85,
        110, 105, 116, 161, 103, 78, 101, 119, 116, 121, 112, 101, 32, 161, 101, 84, 117, 112, 108,
        101, 130, 7, 101, 115, 101, 118, 101, 110, 161, 102, 83, 116, 114, 117, 99, 116, 162, 100,
        102, 108, 97, 103, 245, 102, 110, 101, 115, 116, 101, 100, 161, 103, 78, 101, 119, 116,
        121, 112, 101, 58, 127, 255, 255, 255, 102, 99, 111, 117, 110, 116, 115, 162, 97, 97, 1,
        97, 98, 26, 255, 255, 255, 255,
    ];

    const CODECS: [Codec; 2] = [Codec::Postcard, Codec::Cbor];

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Shape {
        Unit,
        Newtype(i32),
        Tuple(u8, String),
        Struct {
            flag: bool,
            nested: Option<Box<Shape>>,
        },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sample {
        payload: Vec<u8>,
        text: String,
        some: Option<u16>,
        none: Option<u16>,
        signed: i64,
        float: f64,
        letter: char,
        unit: (),
        pair: (u8, i16),
        v4: SocketAddr,
        v6: SocketAddr,
        id: Uuid,
        shapes: Vec<Shape>,
        counts: BTreeMap<String, u32>,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Transfer {
        from: u64,
        to: u64,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct SwappedTransfer {
        to: u64,
        from: u64,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct FromTo(u64, u64);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct ToFrom(u64, u64);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Skippable {
        #[serde(skip_serializing_if = "Option::is_none")]
        a: Option<u8>,
        b: u8,
        c: u32,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Command {
        Start,
        Stop,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum PausableCommand {
        Start,
        Pause,
        Stop,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum ReorderedCommand {
        Stop,
        Start,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Count {
        n: u32,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct SignedCount {
        n: i32,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Note {
        text: String,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct PrioritizedNote {
        text: String,
        #[serde(default)]
        priority: u8,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct StrictNote {
        text: String,
        priority: u8,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct RankedNote {
        text: String,
        rank: u8,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct AnnotatedNote {
        text: String,
        annotation: Option<String>,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Position(i32, i32);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct ElevatedPosition(i32, i32, #[serde(default)] i32);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct StrictElevatedPosition(i32, i32, i32);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Move {
        To(i32, i32),
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum ElevatedMove {
        To(i32, i32, #[serde(default)] i32),
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum StrictElevatedMove {
        To(i32, i32, i32),
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct DefaultedPosition(i32, #[serde(default)] i32);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct FlatPosition(i32);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum DefaultedMove {
        To(i32, #[serde(default)] i32),
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum FlatMove {
        To(i32),
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Ack;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Upload {
        payload: Vec<u8>,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct ByteStringUpload {
        #[serde(with = "serde_bytes")]
        payload: Vec<u8>,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Message {
        Upload { payload: Vec<u8> },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum ByteStringMessage {
        Upload {
            #[serde(with = "serde_bytes")]
            payload: Vec<u8>,
        },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "kind", content = "body")]
    enum AdjacentMessage {
        Upload { payload: Vec<u8> },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "kind", content = "body")]
    enum ByteStringAdjacentMessage {
        Upload {
            #[serde(with = "serde_bytes")]
            payload: Vec<u8>,
        },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "kind")]
    enum TaggedMessage {
        Upload { payload: Vec<u8> },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "kind")]
    enum ByteStringTaggedMessage {
        Upload {
            #[serde(with = "serde_bytes")]
            payload: Vec<u8>,
        },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum UntaggedMessage {
        Upload { payload: Vec<u8> },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum ByteStringUntaggedMessage {
        Upload {
            #[serde(with = "serde_bytes")]
            payload: Vec<u8>,
        },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct FlattenedUpload {
        seq: u32,
        #[serde(flatten)]
        upload: Upload,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct ByteStringFlattenedUpload {
        seq: u32,
        #[serde(flatten)]
        upload: ByteStringUpload,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Tree {
        Leaf,
        Node(Box<Tree>),
    }

    #[derive(Debug, PartialEq, Eq, Serialize)]
    struct Text(String);

    impl<'de> Deserialize<'de> for Text {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_str(TextVisitor)
        }
    }

    struct TextVisitor;

    impl Visitor<'_> for TextVisitor {
        type Value = Text;

        fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
            formatter.write_str("a text")
        }

        fn visit_str<E>(self, text: &str) -> Result<Text, E>
        where
            E: de::Error,
        {
            Ok(Text(text.to_owned()))
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Bytes(Vec<u8>);

    impl Serialize for Bytes {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.serialize_bytes(&self.0)
        }
    }

    impl<'de> Deserialize<'de> for Bytes {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_bytes(BytesVisitor)
        }
    }

    struct BytesVisitor;

    impl Visitor<'_> for BytesVisitor {
        type Value = Bytes;

        fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
            formatter.write_str("a byte string")
        }

        fn visit_bytes<E>(self, bytes: &[u8]) -> Result<Bytes, E>
        where
            E: de::Error,
        {
            Ok(Bytes(bytes.to_owned()))
        }
    }

    struct Unencodable;

    impl Serialize for Unencodable {
        fn serialize<S>(&self, _: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Err(ser::Error::custom("refused on purpose"))
        }
    }

    fn sample() -> Sample {
        Sample {
            payload: (0..=255).collect(),
            text: "grüße".to_string(),
            some: Some(300),
            none: None,
            signed: -7,
            float: -1.5,
            letter: 'λ',
            unit: (),
            pair: (255, -300),
            v4: "127.0.0.1:2552".parse().expect("an address"),
            v6: "[::1]:2553".parse().expect("an address"),
            id: Uuid::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210),
            shapes: vec![
                Shape::Unit,
                Shape::Newtype(-1),
                Shape::Tuple(7, "seven".to_string()),
                Shape::Struct {
                    flag: true,
                    nested: Some(Box::new(Shape::Newtype(i32::MIN))),
                },
            ],
            counts: BTreeMap::from([("a".to_string(), 1), ("b".to_string(), u32::MAX)]),
        }
    }

    fn received<T, M>(codec: Codec, message: &M) -> Result<T, CodecError>
    where
        T: DeserializeOwned,
        M: Serialize,
    {
        let payload = codec.encode(message).expect("encodes");
        codec.decode(&payload)
    }

    fn assert_decode_each_other<P, B>(plain: &P, byte_string: &B)
    where
        P: Serialize + DeserializeOwned + PartialEq + Debug,
        B: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        assert_eq!(
            &received::<B, _>(Codec::Cbor, plain).expect("decodes"),
            byte_string
        );
        assert_eq!(
            &received::<P, _>(Codec::Cbor, byte_string).expect("decodes"),
            plain
        );
    }

    fn assert_only_the_byte_string_decodes_the_other<P, B>(plain: &P, byte_string: &B)
    where
        P: Serialize + DeserializeOwned + Debug,
        B: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        assert_eq!(
            &received::<B, _>(Codec::Cbor, plain).expect("decodes"),
            byte_string
        );
        assert_matches!(
            received::<P, _>(Codec::Cbor, byte_string),
            Err(CodecError::Decode(_))
        );
    }

    fn tree(depth: usize) -> Tree {
        (0..depth).fold(Tree::Leaf, |tree, _| Tree::Node(Box::new(tree)))
    }

    fn nested(depth: usize) -> Value {
        (0..depth).fold(Value::Null, |value, _| Value::Array(vec![value]))
    }

    fn assert_fails_to_decode_in_buffered_shapes<T>(value: T)
    where
        T: Copy + Debug + Serialize + DeserializeOwned,
    {
        assert_matches!(
            received::<InternallyTagged<T>, _>(Codec::Cbor, &InternallyTagged::new(value)),
            Err(CodecError::Decode(_)),
            "{value:?}"
        );
        assert_matches!(
            received::<Untagged<T>, _>(Codec::Cbor, &Untagged::new(value)),
            Err(CodecError::Decode(_)),
            "{value:?}"
        );
        assert_matches!(
            received::<Flattened<T>, _>(Codec::Cbor, &Flattened::new(value)),
            Err(CodecError::Decode(_)),
            "{value:?}"
        );
    }

    /// A typed decode yields the value, and a payload of another type is a decoding failure.
    #[test]
    fn decode_yields_the_value_and_rejects_another_type() {
        for codec in CODECS {
            let payload = codec.encode("hello").expect("encodes");

            assert_eq!(codec.decode::<String>(&payload).expect("decodes"), "hello");
            assert_matches!(
                codec.decode::<u64>(&payload),
                Err(CodecError::Decode(_)),
                "{codec:?}"
            );
        }
    }

    /// Payloads decode from and encode into their pinned bytes in each codec, across the serde
    /// shapes a message can take.
    #[test]
    fn payloads_match_their_pinned_bytes() {
        for (codec, pinned) in [
            (Codec::Postcard, POSTCARD_SAMPLE_PAYLOAD),
            (Codec::Cbor, CBOR_SAMPLE_PAYLOAD),
        ] {
            assert_eq!(
                codec.encode(&sample()).expect("encodes"),
                pinned,
                "{codec:?}"
            );
            assert_eq!(
                codec.decode::<Sample>(pinned).expect("decodes"),
                sample(),
                "{codec:?}"
            );
        }
    }

    /// Payload bytes which do not decode into the expected type are reported as a decoding
    /// failure, never as an encoding one.
    #[test]
    fn undecodable_payloads_name_the_direction() {
        for codec in CODECS {
            let payload = codec.encode(&u64::MAX).expect("encodes");

            let Err(error) = codec.decode::<bool>(&payload) else {
                panic!("{codec:?} decoded a bool from a u64 payload");
            };

            assert_matches!(error, CodecError::Decode(_), "{codec:?}");
        }
    }

    /// A message which fails to serialize is reported as an encoding failure, never as a decoding
    /// one.
    #[test]
    fn unencodable_messages_name_the_direction() {
        for codec in CODECS {
            let Err(error) = codec.encode(&Unencodable) else {
                panic!("{codec:?} encoded a failing serialization");
            };

            assert_matches!(error, CodecError::Encode(_), "{codec:?}");
        }
    }

    /// The codec is chosen by name in a config file, the same name it announces at the
    /// handshake.
    #[cfg(feature = "serde")]
    #[test]
    fn a_codec_is_selected_by_name() {
        for (name, expected) in [("postcard", Codec::Postcard), ("cbor", Codec::Cbor)] {
            let codec =
                serde_json::from_value::<Codec>(Value::from(name)).expect("the codec is valid");
            assert_eq!(codec, expected);
            assert_eq!(codec.name(), name);
        }

        assert!(serde_json::from_str::<Codec>(r#""postcrad""#).is_err());
    }

    /// A payload with bytes left after the message is corrupt or from a mismatched type and must
    /// be rejected: both codecs deserialize a prefix and would otherwise accept it silently.
    #[test]
    fn trailing_payload_bytes_are_rejected() {
        for codec in CODECS {
            let mut payload = codec.encode(&u64::MAX).expect("encodes");
            payload.push(0);

            let Err(error) = codec.decode::<u64>(&payload) else {
                panic!("{codec:?} decoded a payload with trailing bytes");
            };

            assert_matches!(error, CodecError::Decode(_), "{codec:?}");
        }
    }

    /// Bytes which are no message in a codec's format are a decoding failure, not a panic or a
    /// default value: an empty payload, a truncated one and noise.
    #[test]
    fn garbage_does_not_decode() {
        for codec in CODECS {
            let mut truncated = codec.encode(&sample()).expect("encodes");
            truncated.pop();

            for garbage in [&[][..], &truncated, &[0xff; 16]] {
                assert_matches!(
                    codec.decode::<Sample>(garbage),
                    Err(CodecError::Decode(_)),
                    "{codec:?} decoded {garbage:?}"
                );
            }
        }
    }

    /// CBOR matches a struct's fields by name, so two fields of one type swapped decode
    /// correctly. Postcard is positional and decodes them crosswise.
    #[test]
    fn swapped_fields_decode_by_name_under_cbor() {
        let transfer = Transfer { from: 1, to: 2 };

        assert_eq!(
            received::<SwappedTransfer, _>(Codec::Cbor, &transfer).expect("decodes"),
            SwappedTransfer { to: 2, from: 1 }
        );
        assert_eq!(
            received::<SwappedTransfer, _>(Codec::Postcard, &transfer).expect("decodes"),
            SwappedTransfer { to: 1, from: 2 }
        );
    }

    /// A tuple struct has no field names, so under CBOR as under postcard `FromTo(1, 2)` arrives
    /// as `ToFrom(1, 2)`, with `from` and `to` crosswise.
    #[test]
    fn swapped_tuple_fields_decode_crosswise_under_both_codecs() {
        for codec in CODECS {
            assert_eq!(
                received::<ToFrom, _>(codec, &FromTo(1, 2)).expect("decodes"),
                ToFrom(1, 2),
                "{codec:?}"
            );
        }
    }

    /// Postcard writes nothing for a field which `skip_serializing_if` skips, so the receiver reads
    /// the next field's bytes in its place, even with the same type on both sides. Depending on the
    /// value, that decodes another value without an error or fails to decode. CBOR matches the
    /// fields by name and reads the missing `Option` as `None`.
    #[test]
    fn a_skipped_field_shifts_the_later_fields_under_postcard() {
        let sent = Skippable {
            a: None,
            b: 1,
            c: 16_384,
        };

        assert_eq!(
            Codec::Postcard.encode(&sent).expect("encodes"),
            [0x01, 0x80, 0x80, 0x01]
        );
        assert_eq!(
            received::<Skippable, _>(Codec::Postcard, &sent).expect("decodes"),
            Skippable {
                a: Some(128),
                b: 128,
                c: 1
            }
        );
        assert_eq!(
            received::<Skippable, _>(Codec::Cbor, &sent).expect("decodes"),
            sent
        );

        let sent = Skippable {
            a: None,
            b: 1,
            c: 1,
        };

        assert_matches!(
            received::<Skippable, _>(Codec::Postcard, &sent),
            Err(CodecError::Decode(_))
        );
    }

    /// CBOR matches a variant by name, so a variant inserted before another and the variants
    /// reordered decode correctly. Postcard sends the variant's index and decodes another variant.
    #[test]
    fn inserted_and_reordered_variants_decode_by_name_under_cbor() {
        assert_eq!(
            received::<PausableCommand, _>(Codec::Cbor, &Command::Stop).expect("decodes"),
            PausableCommand::Stop
        );
        assert_eq!(
            received::<ReorderedCommand, _>(Codec::Cbor, &Command::Stop).expect("decodes"),
            ReorderedCommand::Stop
        );

        assert_eq!(
            received::<PausableCommand, _>(Codec::Postcard, &Command::Stop).expect("decodes"),
            PausableCommand::Pause
        );
        assert_eq!(
            received::<ReorderedCommand, _>(Codec::Postcard, &Command::Stop).expect("decodes"),
            ReorderedCommand::Start
        );
    }

    /// Under CBOR an integer field whose type changed decodes as the same number where the new
    /// type holds it, and fails to decode where it does not. Postcard decodes another number for
    /// both.
    #[test]
    fn a_changed_integer_type_decodes_as_the_same_number_or_fails_under_cbor() {
        assert_eq!(
            received::<SignedCount, _>(Codec::Cbor, &Count { n: 7 }).expect("decodes"),
            SignedCount { n: 7 }
        );
        assert_matches!(
            received::<SignedCount, _>(Codec::Cbor, &Count { n: 3_000_000_000 }),
            Err(CodecError::Decode(_))
        );
        assert_matches!(
            received::<Count, _>(Codec::Cbor, &SignedCount { n: -1 }),
            Err(CodecError::Decode(_))
        );

        assert_eq!(
            received::<SignedCount, _>(Codec::Postcard, &Count { n: 7 }).expect("decodes"),
            SignedCount { n: -4 }
        );
        assert_eq!(
            received::<SignedCount, _>(Codec::Postcard, &Count { n: 3_000_000_000 })
                .expect("decodes"),
            SignedCount { n: 1_500_000_000 }
        );
        assert_eq!(
            received::<Count, _>(Codec::Postcard, &SignedCount { n: -1 }).expect("decodes"),
            Count { n: 1 }
        );
    }

    /// Under CBOR a named field added with `#[serde(default)]` decodes in both directions: old code
    /// skips it, and new code defaults it where it is missing. Under postcard both directions
    /// fail.
    #[test]
    fn a_field_added_with_a_default_decodes_both_ways_under_cbor() {
        let note = Note {
            text: "hello".to_string(),
        };
        let prioritized = PrioritizedNote {
            text: "hello".to_string(),
            priority: 3,
        };

        assert_eq!(
            received::<Note, _>(Codec::Cbor, &prioritized).expect("decodes"),
            note
        );
        assert_eq!(
            received::<PrioritizedNote, _>(Codec::Cbor, &note).expect("decodes"),
            PrioritizedNote {
                text: "hello".to_string(),
                priority: 0,
            }
        );

        assert_matches!(
            received::<Note, _>(Codec::Postcard, &prioritized),
            Err(CodecError::Decode(_))
        );
        assert_matches!(
            received::<PrioritizedNote, _>(Codec::Postcard, &note),
            Err(CodecError::Decode(_))
        );
    }

    /// Under CBOR a field added to a tuple struct or a tuple variant fails to decode at old code,
    /// with or without `#[serde(default)]`.
    #[test]
    fn a_field_added_to_a_tuple_struct_or_variant_fails_to_decode_at_old_code_under_cbor() {
        assert_matches!(
            received::<Position, _>(Codec::Cbor, &StrictElevatedPosition(1, 2, 3)),
            Err(CodecError::Decode(_))
        );
        assert_matches!(
            received::<Position, _>(Codec::Cbor, &ElevatedPosition(1, 2, 3)),
            Err(CodecError::Decode(_))
        );

        assert_matches!(
            received::<Move, _>(Codec::Cbor, &StrictElevatedMove::To(1, 2, 3)),
            Err(CodecError::Decode(_))
        );
        assert_matches!(
            received::<Move, _>(Codec::Cbor, &ElevatedMove::To(1, 2, 3)),
            Err(CodecError::Decode(_))
        );
    }

    /// Under CBOR a removed field fails to decode at old code, and so does a field replaced by
    /// another, unless old code defaults the field. A named `Option` field counts as defaulted.
    /// Postcard decodes the replacement as the old field.
    #[test]
    fn a_removed_or_replaced_field_fails_to_decode_at_old_code_under_cbor() {
        let note = Note {
            text: "hello".to_string(),
        };
        let ranked = RankedNote {
            text: "hello".to_string(),
            rank: 3,
        };

        assert_matches!(
            received::<StrictNote, _>(Codec::Cbor, &note),
            Err(CodecError::Decode(_))
        );
        assert_matches!(
            received::<StrictNote, _>(Codec::Cbor, &ranked),
            Err(CodecError::Decode(_))
        );
        assert_eq!(
            received::<PrioritizedNote, _>(Codec::Cbor, &ranked).expect("decodes"),
            PrioritizedNote {
                text: "hello".to_string(),
                priority: 0,
            }
        );
        assert_eq!(
            received::<AnnotatedNote, _>(Codec::Cbor, &note).expect("decodes"),
            AnnotatedNote {
                text: "hello".to_string(),
                annotation: None,
            }
        );

        assert_matches!(
            received::<StrictNote, _>(Codec::Postcard, &note),
            Err(CodecError::Decode(_))
        );
        assert_eq!(
            received::<StrictNote, _>(Codec::Postcard, &ranked).expect("decodes"),
            StrictNote {
                text: "hello".to_string(),
                priority: 3,
            }
        );
    }

    /// Under CBOR a tuple struct or a tuple variant reduced to one field becomes a newtype struct
    /// or a newtype variant, which fails to decode at old code even with `#[serde(default)]` on the
    /// removed field. With two fields left, old code defaults it.
    #[test]
    fn a_tuple_struct_or_variant_reduced_to_one_field_fails_to_decode_at_old_code_under_cbor() {
        assert_matches!(
            received::<DefaultedPosition, _>(Codec::Cbor, &FlatPosition(1)),
            Err(CodecError::Decode(_))
        );
        assert_matches!(
            received::<DefaultedMove, _>(Codec::Cbor, &FlatMove::To(1)),
            Err(CodecError::Decode(_))
        );

        assert_eq!(
            received::<ElevatedPosition, _>(Codec::Cbor, &Position(1, 2)).expect("decodes"),
            ElevatedPosition(1, 2, 0)
        );
        assert_eq!(
            received::<ElevatedMove, _>(Codec::Cbor, &Move::To(1, 2)).expect("decodes"),
            ElevatedMove::To(1, 2, 0)
        );
    }

    /// Under CBOR a new variant sent to old code fails to decode. Postcard decodes a variant
    /// inserted before others as the old variant at its index.
    #[test]
    fn a_new_variant_fails_to_decode_at_old_code_under_cbor() {
        assert_matches!(
            received::<Command, _>(Codec::Cbor, &PausableCommand::Pause),
            Err(CodecError::Decode(_))
        );

        assert_eq!(
            received::<Command, _>(Codec::Postcard, &PausableCommand::Pause).expect("decodes"),
            Command::Stop
        );
    }

    /// CBOR writes `Some(None)`, `Some(())` and `Some` of a unit struct as null and reads them back
    /// as `None`, without an error, where postcard keeps them.
    #[test]
    fn cbor_reads_some_none_and_some_unit_back_as_none() {
        let value = Some(None::<u32>);

        assert_eq!(
            received::<Option<Option<u32>>, _>(Codec::Cbor, &value).expect("decodes"),
            None
        );
        assert_eq!(
            received::<Option<Option<u32>>, _>(Codec::Postcard, &value).expect("decodes"),
            value
        );

        assert_eq!(
            received::<Option<()>, _>(Codec::Cbor, &Some(())).expect("decodes"),
            None
        );
        assert_eq!(
            received::<Option<()>, _>(Codec::Postcard, &Some(())).expect("decodes"),
            Some(())
        );

        assert_eq!(
            received::<Option<Ack>, _>(Codec::Cbor, &Some(Ack)).expect("decodes"),
            None
        );
        assert_eq!(
            received::<Option<Ack>, _>(Codec::Postcard, &Some(Ack)).expect("decodes"),
            Some(Ack)
        );
    }

    /// Postcard writes a plain `Vec<u8>` field and one declared with
    /// `#[serde(with = "serde_bytes")]` as the same bytes. CBOR writes an array and a byte string.
    /// Either declaration still decodes the other's payload in a struct and in an externally or
    /// adjacently tagged enum. Inside an internally tagged or untagged enum or a flattened struct,
    /// which serde decodes from a buffered copy, the plain field fails to decode the byte string,
    /// while the declared field still decodes the array.
    #[test]
    fn a_vec_of_bytes_and_a_byte_string_decode_each_other_unless_buffered_under_cbor() {
        let bytes = (0..=255).collect::<Vec<u8>>();
        let plain = Upload {
            payload: bytes.clone(),
        };
        let byte_string = ByteStringUpload {
            payload: bytes.clone(),
        };

        assert_eq!(
            Codec::Postcard.encode(&plain).expect("encodes"),
            Codec::Postcard.encode(&byte_string).expect("encodes")
        );
        assert!(
            Codec::Cbor
                .encode(&plain)
                .expect("encodes")
                .starts_with(b"\xa1\x67payload\x99\x01\x00")
        );
        assert_eq!(
            Codec::Cbor.encode(&byte_string).expect("encodes"),
            [b"\xa1\x67payload\x59\x01\x00".as_slice(), &bytes].concat()
        );

        assert_decode_each_other(&plain, &byte_string);
        assert_eq!(
            received::<ByteStringUpload, _>(Codec::Cbor, &byte_string).expect("decodes"),
            byte_string
        );
        assert_decode_each_other(
            &Message::Upload {
                payload: bytes.clone(),
            },
            &ByteStringMessage::Upload {
                payload: bytes.clone(),
            },
        );
        assert_decode_each_other(
            &AdjacentMessage::Upload {
                payload: bytes.clone(),
            },
            &ByteStringAdjacentMessage::Upload {
                payload: bytes.clone(),
            },
        );

        assert_only_the_byte_string_decodes_the_other(
            &TaggedMessage::Upload {
                payload: bytes.clone(),
            },
            &ByteStringTaggedMessage::Upload {
                payload: bytes.clone(),
            },
        );
        assert_only_the_byte_string_decodes_the_other(
            &UntaggedMessage::Upload {
                payload: bytes.clone(),
            },
            &ByteStringUntaggedMessage::Upload {
                payload: bytes.clone(),
            },
        );
        assert_only_the_byte_string_decodes_the_other(
            &FlattenedUpload {
                seq: 7,
                upload: plain,
            },
            &ByteStringFlattenedUpload {
                seq: 7,
                upload: byte_string,
            },
        );
    }

    /// CBOR decodes 256 levels of nesting, but only 255 nodes of [Tree], since its leaf takes a
    /// level too. A message one level deeper still encodes, so the sender sends it, and fails to
    /// decode at the receiver on ciborium's recursion limit.
    #[test]
    fn cbor_decodes_at_most_256_levels_of_nesting() {
        assert_eq!(
            received::<Value, _>(Codec::Cbor, &nested(256)).expect("decodes"),
            nested(256)
        );
        assert_eq!(
            received::<Tree, _>(Codec::Cbor, &tree(255)).expect("decodes"),
            tree(255)
        );

        let payload = Codec::Cbor
            .encode(&nested(257))
            .expect("the sender encodes 257 levels");
        let error = Codec::Cbor
            .decode::<Value>(&payload)
            .expect_err("the receiver refuses 257 levels");
        assert_matches!(error, CodecError::Decode(_));
        assert_matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<ciborium::de::Error<io::Error>>()),
            Some(ciborium::de::Error::RecursionLimitExceeded)
        );

        let payload = Codec::Cbor
            .encode(&tree(256))
            .expect("the sender encodes 256 nodes");
        let error = Codec::Cbor
            .decode::<Tree>(&payload)
            .expect_err("the receiver refuses 256 nodes");
        assert_matches!(error, CodecError::Decode(_));
        assert_matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<ciborium::de::Error<io::Error>>()),
            Some(ciborium::de::Error::RecursionLimitExceeded)
        );
    }

    /// CBOR reads back a text or a byte string of any length. Ciborium hands one to a type which
    /// deserializes through `deserialize_str` or `deserialize_bytes` only if it fits the scratch
    /// buffer. The first two lengths give the longest payload for the buffer on the stack and the
    /// shortest beyond it.
    #[test]
    fn cbor_reads_back_text_and_bytes_of_any_length() {
        for len in [SCRATCH_LEN - 3, SCRATCH_LEN - 2, SCRATCH_LEN + 1, 100_000] {
            let text = Text("x".repeat(len));
            assert_eq!(
                received::<Text, _>(Codec::Cbor, &text).expect("decodes"),
                text
            );

            let bytes = Bytes(vec![7; len]);
            assert_eq!(
                received::<Bytes, _>(Codec::Cbor, &bytes).expect("decodes"),
                bytes
            );
        }
    }

    /// CBOR writes a `SocketAddr` and an `IpAddr` in their compact form. Serde decodes an
    /// internally tagged enum, an untagged enum and a flattened struct from a buffered copy, which
    /// asks for the string form. So an address in one of these shapes encodes and fails to decode.
    #[test]
    fn cbor_fails_to_decode_an_address_in_a_buffered_shape() {
        let addr = SocketAddr::from(([10, 0, 0, 1], 7));

        assert_fails_to_decode_in_buffered_shapes(addr);
        assert_fails_to_decode_in_buffered_shapes(addr.ip());
    }
}
