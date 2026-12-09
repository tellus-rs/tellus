use crate::{
    ActorId, ActorRef,
    actor_ref::Sink,
    cluster::{
        codec::CodecError,
        endpoint::{self, EndpointInner},
        manifest::{self, Manifest},
        node::NodeId,
        registry::LocalRefError,
        schema::Schema,
        sink::RemoteSink,
    },
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use thiserror::Error;

/// A reference which cannot be serialized or resolved out of band.
#[derive(Debug, Error)]
pub enum RefError {
    /// The remoting endpoint has not been started, see
    /// [start_endpoint](crate::cluster::start_endpoint).
    #[error("remoting endpoint not started")]
    EndpointNotStarted,

    /// The reference names another message type than the one it is resolved as, compared by
    /// [Manifest].
    #[error("reference of another message type")]
    TypeMismatch,

    /// The reference names an actor of this node which is not bound anymore, i.e. it has
    /// terminated.
    #[error("no actor bound under this reference")]
    Unbound,

    /// The reference bytes cannot be encoded or decoded.
    #[error(transparent)]
    Codec(#[from] CodecError),
}

impl From<LocalRefError> for RefError {
    fn from(error: LocalRefError) -> Self {
        match error {
            LocalRefError::Unbound => RefError::Unbound,
            LocalRefError::MessageType => RefError::TypeMismatch,
        }
    }
}

/// Serialize a reference for out of band exchange, e.g. via configuration or command line, using
/// the endpoint's codec. This is the bootstrap mechanism: any further reference travels inside a
/// message told to an already resolved one. The bytes carry the message type's [Manifest] next to
/// the reference, so [deserialize_ref] can refuse a resolution as another type.
///
/// # Errors
/// Fails if the endpoint is not started, or if the reference cannot be encoded.
///
/// # Panics
/// Panics in debug builds if another type of this process has claimed the same
/// [Manifest::MANIFEST] as `M`.
pub fn serialize_ref<M>(actor_ref: &ActorRef<M>) -> Result<Vec<u8>, RefError>
where
    M: Manifest + Send + 'static,
{
    manifest::claim::<M>();
    let endpoint = endpoint::get().ok_or(RefError::EndpointNotStarted)?;
    let bytes = endpoint.codec().encode(&(M::MANIFEST, actor_ref))?;
    Ok(bytes)
}

/// Resolve a reference serialized by [serialize_ref] on another node, using the endpoint's codec.
/// A reference serialized for another message type is refused rather than resolved into one which
/// drops every message told to it.
///
/// # Errors
/// Fails if the endpoint is not started, if the bytes cannot be decoded, if they name an actor of
/// this node which has terminated, or if they were serialized for another message type.
///
/// # Panics
/// Panics in debug builds if another type of this process has claimed the same
/// [Manifest::MANIFEST] as `M`.
pub fn deserialize_ref<M>(bytes: &[u8]) -> Result<ActorRef<M>, RefError>
where
    M: Manifest + Send + 'static,
{
    manifest::claim::<M>();
    let endpoint = endpoint::get().ok_or(RefError::EndpointNotStarted)?;

    let (manifest, WireRef { node, id }) = endpoint.codec().decode::<(String, WireRef)>(bytes)?;

    if manifest != M::MANIFEST {
        return Err(RefError::TypeMismatch);
    }

    let actor_ref = resolve(endpoint, node, id)?;
    Ok(actor_ref)
}

#[cfg_attr(docsrs, doc(cfg(feature = "cluster")))]
impl<M> Serialize for ActorRef<M>
where
    M: Schema + Send + 'static,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let Some(endpoint) = endpoint::get() else {
            return Err(ser::Error::custom(RefError::EndpointNotStarted));
        };

        let node = match self.sink() {
            Sink::Remote(remote_sink) => remote_sink.node(),

            Sink::Local(_) => {
                endpoint.registry().bind(self);
                endpoint.node()
            }
        };

        WireRef {
            node,
            id: self.actor_id(),
        }
        .serialize(serializer)
    }
}

#[cfg_attr(docsrs, doc(cfg(feature = "cluster")))]
impl<'de, M> Deserialize<'de> for ActorRef<M>
where
    M: Schema + Send + 'static,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let WireRef { node, id } = WireRef::deserialize(deserializer)?;

        let Some(endpoint) = endpoint::get() else {
            return Err(de::Error::custom(RefError::EndpointNotStarted));
        };

        resolve(endpoint, node, id).map_err(|error| de::Error::custom(RefError::from(error)))
    }
}

/// A reference to a local actor resolves to the local one, so a round trip comes home unchanged.
pub(crate) fn resolve<M>(
    endpoint: &EndpointInner,
    node: NodeId,
    id: ActorId,
) -> Result<ActorRef<M>, LocalRefError>
where
    M: Schema + Send + 'static,
{
    if node == endpoint.node() {
        endpoint.registry().local_ref::<M>(id)
    } else {
        Ok(ActorRef::remote(id, RemoteSink::new(node)))
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct WireRef {
    node: NodeId,
    id: ActorId,
}

#[cfg(test)]
mod tests {
    use crate::{
        ActorId, ActorRef,
        actor_ref::Sink,
        cbor::shapes::{self, InternallyTagged, Shapes},
        cluster::{
            codec::Codec,
            endpoint::{self, EndpointConfig, EndpointInner},
            manifest::Manifest,
            node::NodeId,
            schema::Schema,
            sink::RemoteSink,
            wire::{WireRef, deserialize_ref, serialize_ref},
        },
    };
    use serde::{Deserialize, Serialize};

    /// The pinned bytes of a manifest and a [WireRef], as a peer of an earlier build sends them.
    const WIRE_REF_PAYLOAD: &[u8] = &[
        19, 116, 101, 108, 108, 117, 115, 46, 116, 101, 115, 116, 46, 82, 101, 113, 117, 101, 115,
        116, 0, 127, 0, 0, 1, 248, 19, 16, 1, 161, 219, 7, 101, 218, 119, 87, 150, 37, 188, 240,
        109, 92, 4, 57, 16, 1, 161, 219, 7, 101, 218, 119, 87, 150, 37, 188, 241, 177, 116, 192,
        75,
    ];

    /// An actor reference decodes from its pinned bytes and encodes back into the same bytes.
    #[test]
    fn a_wire_ref_matches_its_pinned_bytes() {
        let (manifest, wire_ref) = Codec::Postcard
            .decode::<(String, WireRef)>(WIRE_REF_PAYLOAD)
            .expect("decodes");

        assert_eq!(manifest, "tellus.test.Request");
        assert_eq!(
            wire_ref.node.addr(),
            "127.0.0.1:2552".parse().expect("an address")
        );
        assert_eq!(
            Codec::Postcard
                .encode(&(manifest, wire_ref))
                .expect("encodes"),
            WIRE_REF_PAYLOAD
        );
    }

    /// The manifest precedes the reference, and the node precedes the actor ID: decoding a
    /// remote reference out of hardcoded bytes catches a transposition, which a round trip cannot.
    #[test]
    fn a_serialized_ref_matches_its_pinned_wire_bytes() {
        const INCARNATION: &str = "00010203-0405-0607-0809-0a0b0c0d0e0f";
        const ACTOR: &str = "10111213-1415-1617-1819-1a1b1c1d1e1f";

        let bytes = [
            18, 116, 101, 108, 108, 117, 115, 46, 116, 101, 115, 116, 46, 80, 105, 110, 110, 101,
            100, // manifest "tellus.test.Pinned"
            0, 127, 0, 0, 1, 248, 19, // node address 127.0.0.1:2552
            16, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, // node incarnation
            16, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, // actor ID
        ];

        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        endpoint::with_current(endpoint, || {
            let actor_ref = deserialize_ref::<Pinned>(&bytes).expect("reference resolves");
            let Sink::Remote(sink) = actor_ref.sink() else {
                panic!("not a remote reference");
            };
            assert_eq!(
                sink.node().addr(),
                "127.0.0.1:2552".parse().expect("an address")
            );
            assert_eq!(sink.node().incarnation().to_string(), INCARNATION);
            assert_eq!(actor_ref.actor_id().to_string(), ACTOR);
            assert_eq!(
                serialize_ref(&actor_ref).expect("reference serializes"),
                bytes
            );
        });
    }

    /// CBOR writes the address of a reference's node in its compact form, which serde hands to a
    /// human-readable deserializer inside an internally tagged enum, an untagged enum and a
    /// flattened struct.
    #[test]
    fn a_ref_decodes_in_every_shape_under_cbor() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let node = NodeId::new("127.0.0.1:2552".parse().expect("valid address"));
        let actor_ref = ActorRef::<u64>::remote(ActorId::new(), RemoteSink::new(node));

        let decoded = endpoint::with_current(endpoint, || {
            shapes::decoded_under_cbor(|| actor_ref.clone())
        });
        let InternallyTagged::Value { value: tagged_ref } =
            endpoint::with_current(endpoint, || {
                let payload = Codec::Cbor
                    .encode(&InternallyTagged::new(actor_ref.clone()))
                    .expect("encodes");
                Codec::Cbor
                    .decode::<InternallyTagged<ActorRef<u64>>>(&payload)
                    .expect("decodes")
            });

        for decoded in decoded {
            assert_eq!(decoded, Shapes::new(|| actor_ref.clone()));
        }
        let Sink::Remote(sink) = tagged_ref.sink() else {
            panic!("not a remote reference");
        };
        assert_eq!(sink.node(), node);
    }

    /// Postcard, which serves no self-describing decode, reads the address of a reference's node
    /// in its compact form.
    #[test]
    fn a_ref_round_trips_under_postcard() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let node = NodeId::new("[::1]:2552".parse().expect("valid address"));
        let actor_ref = ActorRef::<u64>::remote(ActorId::new(), RemoteSink::new(node));

        let decoded = endpoint::with_current(endpoint, || {
            let payload = Codec::Postcard.encode(&actor_ref).expect("encodes");
            Codec::Postcard
                .decode::<ActorRef<u64>>(&payload)
                .expect("decodes")
        });

        assert_eq!(decoded, actor_ref);
        let Sink::Remote(sink) = decoded.sink() else {
            panic!("not a remote reference");
        };
        assert_eq!(sink.node(), node);
    }

    #[derive(Serialize, Deserialize)]
    struct Pinned;

    impl Schema for Pinned {}

    impl Manifest for Pinned {
        const MANIFEST: &'static str = "tellus.test.Pinned";
    }
}
