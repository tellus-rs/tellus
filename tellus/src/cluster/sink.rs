#[cfg(feature = "metrics")]
use crate::metric::{DeadLetter, DeadLetterReason};
use crate::{
    ActorId, AskError, SchemaVersion,
    cluster::{
        codec::{Codec, CodecError},
        endpoint::{self, EndpointInner},
        frame::Frame,
        lanes::LaneError,
        node::NodeId,
        reply::{self, ReplyTag},
        schema::{Peer, Schema},
    },
    traces::Trace,
};
use derive_more::Debug;
use std::borrow::Cow;
use thiserror::Error;

type Encode<M> = fn(&M, Codec, &Peer) -> Result<(SchemaVersion, Vec<u8>), CodecError>;

#[derive(Debug)]
pub(crate) struct RemoteSink<M> {
    node: NodeId,
    #[debug(skip)]
    encode: Encode<M>,
}

impl<M> RemoteSink<M> {
    pub(crate) fn new(node: NodeId) -> Self
    where
        M: Schema,
    {
        Self {
            node,
            encode: M::encode,
        }
    }

    pub(crate) fn node(&self) -> NodeId {
        self.node
    }

    /// The minted reply tags are returned, so an ask giving up can release what it carried.
    pub(crate) fn try_send_message(
        &self,
        target: ActorId,
        message: M,
        trace: Trace,
    ) -> Result<Vec<ReplyTag>, RemoteSendError> {
        let endpoint = endpoint::get().ok_or(RemoteSendError::EndpointNotStarted)?;
        let peer = endpoint.peer(self.node);

        encode_and_send(
            endpoint,
            self.node,
            endpoint.frame_limit_toward(&peer),
            || (self.encode)(&message, endpoint.codec(), &peer),
            |schema_version, payload, reply_tags| Frame::Message {
                target,
                reply_tags: reply_tags.to_vec(),
                schema_version,
                payload: Cow::Owned(payload),
                trace,
            },
        )
    }
}

impl<M> Clone for RemoteSink<M> {
    fn clone(&self) -> Self {
        Self {
            node: self.node,
            encode: self.encode,
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum RemoteSendError {
    #[error("remoting endpoint not started")]
    EndpointNotStarted,

    #[error(transparent)]
    Lane(#[from] LaneError),

    #[error(transparent)]
    Codec(#[from] CodecError),

    #[error("encoded frame of {len} bytes exceeds the maximum frame size of {max} bytes")]
    FrameTooLarge { len: usize, max: usize },
}

#[cfg(feature = "metrics")]
impl DeadLetterReason for RemoteSendError {
    fn dead_letter_reason(&self) -> DeadLetter {
        match self {
            Self::EndpointNotStarted => DeadLetter::EndpointNotStarted,
            Self::Lane(LaneError::OutboundQueueFull(_)) => DeadLetter::OutboundQueueFull,
            Self::Lane(LaneError::NodeUnreachable(_)) => DeadLetter::NodeUnreachable,
            Self::Codec(error) => error.dead_letter_reason(),
            Self::FrameTooLarge { .. } => DeadLetter::FrameTooLarge,
        }
    }
}

impl From<RemoteSendError> for AskError {
    fn from(error: RemoteSendError) -> Self {
        match error {
            RemoteSendError::Lane(LaneError::OutboundQueueFull(_)) => Self::MailboxFull,

            RemoteSendError::Lane(LaneError::NodeUnreachable(_)) => Self::ActorTerminated,

            RemoteSendError::EndpointNotStarted => Self::EndpointNotStarted,

            RemoteSendError::Codec(error) => Self::NotEncodable(error),

            RemoteSendError::FrameTooLarge { len, max } => Self::TooLarge { len, max },
        }
    }
}

pub(crate) fn encode_and_send<E, F>(
    endpoint: &EndpointInner,
    peer: NodeId,
    max_frame_size: usize,
    encode: E,
    into_frame: F,
) -> Result<Vec<ReplyTag>, RemoteSendError>
where
    E: FnOnce() -> Result<(SchemaVersion, Vec<u8>), CodecError>,
    F: FnOnce(SchemaVersion, Vec<u8>, &[ReplyTag]) -> Frame<'static>,
{
    let (encoded, reply_tags) = reply::record_minted(encode);
    send_encoded(
        endpoint,
        peer,
        max_frame_size,
        encoded,
        reply_tags,
        into_frame,
    )
}

/// The reply tags are the ones minted encoding the payload, discarded unless the frame is queued.
/// Stamping precedes queueing, else a reply arriving first finds its entry unstamped.
pub(crate) fn send_encoded<F>(
    endpoint: &EndpointInner,
    peer: NodeId,
    max_frame_size: usize,
    encoded: Result<(SchemaVersion, Vec<u8>), CodecError>,
    reply_tags: Vec<ReplyTag>,
    into_frame: F,
) -> Result<Vec<ReplyTag>, RemoteSendError>
where
    F: FnOnce(SchemaVersion, Vec<u8>, &[ReplyTag]) -> Frame<'static>,
{
    let frame = encoded
        .map_err(RemoteSendError::from)
        .map(|(schema_version, payload)| into_frame(schema_version, payload, &reply_tags));

    let stream = frame.as_ref().ok().and_then(Frame::stream_key);
    let mut cancellations = endpoint.pending_replies().stamp(&reply_tags, peer, stream);

    let sent = frame
        .and_then(|frame| admit_frame(frame, max_frame_size))
        .and_then(|frame| endpoint.send(peer, frame).map_err(RemoteSendError::from));

    match sent {
        Ok(()) => {
            cancellations.extend(endpoint.pending_replies().confirm(&reply_tags));
            reply::send_cancellations(endpoint, cancellations);
            Ok(reply_tags)
        }

        Err(error) => {
            endpoint.pending_replies().discard(&reply_tags);
            Err(error)
        }
    }
}

/// Synchronous, so an oversize ask fails at the send rather than as `NoReply` at the writer.
pub(crate) fn admit_frame(
    frame: Frame<'static>,
    max_frame_size: usize,
) -> Result<Frame<'static>, RemoteSendError> {
    let len = frame
        .encoded_len()
        .map_err(CodecError::make_encoding)
        .map_err(RemoteSendError::Codec)?;
    if len > max_frame_size {
        return Err(RemoteSendError::FrameTooLarge {
            len,
            max: max_frame_size,
        });
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use crate::{
        ActorId, ActorRef, AskError, ReplyTo, SchemaVersion,
        cluster::{
            codec::CodecError,
            endpoint::{self, EndpointConfig, EndpointInner},
            frame::Frame,
            node::NodeId,
            schema::Schema,
            sink::{RemoteSendError, RemoteSink, admit_frame},
        },
        traces::Trace,
    };
    use serde::{Deserialize, Serialize, Serializer, ser};
    use std::{
        assert_matches,
        borrow::Cow,
        num::NonZeroUsize,
        pin::pin,
        task::{Context, Poll, Waker},
        time::Duration,
    };

    /// A request a full outbound queue refuses fails the ask as `MailboxFull` at the send.
    #[tokio::test]
    async fn a_request_refused_by_a_full_outbound_queue_fails_as_mailbox_full() {
        let mut config = EndpointConfig::new("127.0.0.1:1".parse().expect("valid address"));
        config.outbound_capacity = NonZeroUsize::MIN;
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(config);
        let responder =
            remote_ref::<Request>(NodeId::new("127.0.0.1:2".parse().expect("valid address")));

        assert!(asked(endpoint, &responder).is_pending());
        assert_matches!(
            asked(endpoint, &responder),
            Poll::Ready(Err(AskError::MailboxFull))
        );
    }

    /// A request toward an unreachable node, here another incarnation at this node's address,
    /// fails the ask as `ActorTerminated` at the send.
    #[tokio::test]
    async fn a_request_toward_an_unreachable_node_fails_as_actor_terminated() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let responder = remote_ref::<Request>(NodeId::new(endpoint.node().addr()));

        assert_matches!(
            asked(endpoint, &responder),
            Poll::Ready(Err(AskError::ActorTerminated))
        );
    }

    /// A request the codec cannot encode fails the ask as `NotEncodable` at the send.
    #[tokio::test]
    async fn a_request_which_cannot_be_encoded_fails_as_not_encodable() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let responder =
            remote_ref::<Unencodable>(NodeId::new("127.0.0.1:2".parse().expect("valid address")));

        assert_matches!(
            asked(endpoint, &responder),
            Poll::Ready(Err(AskError::NotEncodable(CodecError::Encode(_))))
        );
    }

    /// A request toward another node carries the trace of the span its ask is polled in, and no
    /// trace outside a span.
    #[cfg(feature = "traces")]
    #[tokio::test]
    async fn a_remote_ask_carries_the_trace_of_its_span() {
        use opentelemetry::trace::TracerProvider;
        use opentelemetry_sdk::trace::SdkTracerProvider;
        use tracing::info_span;
        use tracing_subscriber::{Registry, layer::SubscriberExt};

        let (endpoint, mut dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let responder =
            remote_ref::<Request>(NodeId::new("127.0.0.1:2".parse().expect("valid address")));
        let provider = SdkTracerProvider::builder().build();
        let layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("tellus-tests"));
        let _subscriber = tracing::subscriber::set_default(Registry::default().with(layer));
        let client = info_span!("client");
        let trailer = client.in_scope(Trace::current).trailer();
        assert!(trailer.is_some(), "the client span has a trace");

        assert!(client.in_scope(|| asked(endpoint, &responder)).is_pending());
        assert!(asked(endpoint, &responder).is_pending());

        let mut lane = dial_requests.try_recv().expect("a dial request");
        let trailers = lane
            .control_rx
            .try_iter()
            .filter_map(|frame| match frame {
                Frame::Message { trace, .. } => Some(trace.trailer()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(trailers, [trailer, None]);
    }

    /// Admission measures the whole frame, envelope included, not just the payload.
    #[test]
    fn admission_uses_the_exact_encoded_frame_size() {
        let frame = || Frame::Message {
            target: ActorId::new(),
            reply_tags: Vec::new(),
            schema_version: SchemaVersion::new(0),
            payload: Cow::Owned(vec![0; 31]),
            trace: Trace::default(),
        };
        let len = frame().encoded_len().expect("frame size");

        assert!(admit_frame(frame(), len).is_ok());

        assert_matches!(
            admit_frame(frame(), len - 1),
            Err(RemoteSendError::FrameTooLarge { len: actual, max })
                if actual == len && max == len - 1
        );
        assert!(31 < len);
        assert_matches!(
            admit_frame(frame(), 32),
            Err(RemoteSendError::FrameTooLarge { len: actual, max: 32 }) if actual == len
        );
    }

    #[derive(Serialize, Deserialize)]
    struct Request(ReplyTo<u64>);

    impl Schema for Request {}

    impl From<ReplyTo<u64>> for Request {
        fn from(reply_to: ReplyTo<u64>) -> Self {
            Self(reply_to)
        }
    }

    #[derive(Deserialize)]
    struct Unencodable {
        _reply_to: ReplyTo<u64>,
    }

    impl Serialize for Unencodable {
        fn serialize<S>(&self, _: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Err(ser::Error::custom("this request cannot be encoded"))
        }
    }

    impl Schema for Unencodable {}

    impl From<ReplyTo<u64>> for Unencodable {
        fn from(reply_to: ReplyTo<u64>) -> Self {
            Self {
                _reply_to: reply_to,
            }
        }
    }

    fn remote_ref<M>(node: NodeId) -> ActorRef<M>
    where
        M: Schema,
    {
        ActorRef::remote(ActorId::new(), RemoteSink::new(node))
    }

    /// The ask after its first poll, which is when it sends.
    fn asked<M>(
        endpoint: &'static EndpointInner,
        responder: &ActorRef<M>,
    ) -> Poll<Result<u64, AskError>>
    where
        M: From<ReplyTo<u64>>,
    {
        endpoint::with_current(endpoint, || {
            let ask = pin!(responder.ask(Duration::from_secs(60), M::from));
            ask.poll(&mut Context::from_waker(Waker::noop()))
        })
    }
}
