use derive_more::Display;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor, value::MapAccessDeserializer},
};
use std::{
    fmt::{self, Formatter},
    net::SocketAddr,
};
use uuid::Uuid;

/// The identity of one process at an address, opaque: it can be compared, ordered, hashed,
/// printed and serialized, nothing else. Ordered, since UUIDv7 is time based: the younger
/// incarnation on a host compares greater, which is what resolves two incarnations at one address
/// toward the restart.
#[derive(
    Debug, Display, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Incarnation(Uuid);

impl Incarnation {
    fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

/// The identity of one cluster, minted when a node forms it and adopted by every node joining
/// it, opaque: it can be compared, ordered, hashed, printed and serialized, nothing else.
/// Ordered, since UUIDv7 is time based: a cluster formed later compares greater.
#[derive(
    Debug, Display, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ClusterId(Uuid);

impl ClusterId {
    pub(crate) fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

/// Address plus per-process incarnation, so a restart is distinguishable from its predecessor.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[display("{addr}#{incarnation}")]
pub(crate) struct NodeId {
    #[serde(deserialize_with = "deserialize_addr")]
    addr: SocketAddr,
    incarnation: Incarnation,
}

impl NodeId {
    pub(crate) fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            incarnation: Incarnation::new(),
        }
    }

    pub(crate) fn from_parts(addr: SocketAddr, incarnation: Incarnation) -> Self {
        Self { addr, incarnation }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn incarnation(&self) -> Incarnation {
        self.incarnation
    }

    pub(crate) fn covers(&self, other: NodeId) -> bool {
        self.addr == other.addr && other.incarnation <= self.incarnation
    }
}

/// Deserializes a `SocketAddr` as its `Deserialize` does, but also takes the compact form from a
/// human-readable deserializer. Serde decodes an internally tagged enum, an untagged enum and a
/// flattened struct from a buffered copy, which is human readable whatever the format.
pub(crate) fn deserialize_addr<'de, D>(deserializer: D) -> Result<SocketAddr, D::Error>
where
    D: Deserializer<'de>,
{
    if deserializer.is_human_readable() {
        deserializer.deserialize_any(AddrVisitor)
    } else {
        SocketAddr::deserialize(deserializer)
    }
}

struct AddrVisitor;

impl<'de> Visitor<'de> for AddrVisitor {
    type Value = SocketAddr;

    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("socket address")
    }

    fn visit_str<E>(self, addr: &str) -> Result<SocketAddr, E>
    where
        E: de::Error,
    {
        addr.parse().map_err(E::custom)
    }

    fn visit_map<A>(self, map: A) -> Result<SocketAddr, A::Error>
    where
        A: MapAccess<'de>,
    {
        match CompactAddr::deserialize(MapAccessDeserializer::new(map))? {
            CompactAddr::V4(addr) => Ok(SocketAddr::from(addr)),
            CompactAddr::V6(addr) => Ok(SocketAddr::from(addr)),
        }
    }
}

// Serde's compact form of a `SocketAddr` names its variants `V4` and `V6`!
#[derive(Deserialize)]
enum CompactAddr {
    V4(([u8; 4], u16)),
    V6(([u8; 16], u16)),
}

#[cfg(test)]
mod tests {
    use crate::{
        cbor::shapes::{self, Shapes},
        cluster::{
            codec::Codec,
            node::{ClusterId, NodeId},
        },
    };
    use serde_json::json;
    use std::cmp::Ordering;

    const ADDRS: [&str; 2] = ["127.0.0.1:1234", "[::1]:1234"];

    #[test]
    fn a_cluster_formed_later_compares_greater() {
        let earlier = ClusterId::new();
        let later = ClusterId::new();

        assert!(earlier < later);
        assert_ne!(earlier.to_string(), later.to_string());
    }

    /// Supersession resolves toward the younger incarnation by comparing incarnations, so one
    /// minted later must compare greater.
    #[test]
    fn a_younger_incarnation_compares_greater() {
        let addr = "127.0.0.1:1234".parse().expect("valid address");
        let older = NodeId::new(addr).incarnation();
        let younger = NodeId::new(addr).incarnation();

        assert!(older < younger);
        assert!(younger > older);
        assert_eq!(older.cmp(&older), Ordering::Equal);
    }

    /// A node's textual identity is address plus incarnation, so two runs at the same address are
    /// distinguishable in a log line.
    #[test]
    fn a_node_displays_address_and_incarnation() {
        let addr = "127.0.0.1:1234".parse().expect("valid address");
        let node = NodeId::new(addr);
        let restarted = NodeId::new(addr);

        assert_eq!(
            node.to_string(),
            format!("127.0.0.1:1234#{}", node.incarnation())
        );
        assert_ne!(node.to_string(), restarted.to_string());
    }

    /// CBOR writes a node's address in its compact form, which serde hands to a human-readable
    /// deserializer inside an internally tagged enum, an untagged enum and a flattened struct.
    #[test]
    fn a_node_decodes_in_every_shape_under_cbor() {
        for addr in ADDRS {
            let node = NodeId::new(addr.parse().expect("valid address"));

            for decoded in shapes::decoded_under_cbor(|| node) {
                assert_eq!(decoded, Shapes::new(|| node), "{addr}");
            }
        }
    }

    /// Postcard, which serves no self-describing decode, reads a node's address in its compact
    /// form.
    #[test]
    fn a_node_round_trips_under_postcard() {
        for addr in ADDRS {
            let node = NodeId::new(addr.parse().expect("valid address"));

            let payload = Codec::Postcard.encode(&node).expect("encodes");
            assert_eq!(
                Codec::Postcard.decode::<NodeId>(&payload).expect("decodes"),
                node
            );
        }
    }

    /// JSON writes a node's address as a string, which decodes on its own and in every shape.
    #[test]
    fn a_node_writes_its_address_as_a_string_in_json() {
        for addr in ADDRS {
            let node = NodeId::new(addr.parse().expect("valid address"));

            let value = serde_json::to_value(node).expect("serializes");
            assert_eq!(
                value,
                json!({ "addr": addr, "incarnation": node.incarnation().to_string() })
            );
            assert_eq!(
                serde_json::from_value::<NodeId>(value).expect("deserializes"),
                node
            );

            let shapes = Shapes::new(|| node);
            let text = serde_json::to_string(&shapes).expect("serializes");
            assert_eq!(
                serde_json::from_str::<Shapes<NodeId>>(&text).expect("deserializes"),
                shapes
            );
        }
    }
}
