### The CBOR codec of persistence refuses trailing bytes

`Cbor`, the default codec of persistence, used to decode the first value of a stored event or
snapshot and ignore any bytes after it. It now fails with `PayloadError` unless the payload is
exactly one value of the requested type, as `Json` and both codecs of the cluster already do. Bytes
after the value mean a corrupted payload or a type which does not read all of it. tellus writes
every payload as exactly one value. A stream written by tellus whose types did not change hence
recovers as before. The exception is a type which leaves a part of what it writes unread, such as
one with a `#[serde(skip_deserializing)]` field in a tuple variant or in a tuple struct of two or
more fields.

Bytes appended outside tellus, e.g. by a migration script or a store which pads, now make a payload
fail. So does a part of the payload which the type leaves unread: an element of a tuple, a tuple
struct, a fixed-size array or a tuple variant, or the data of an enum variant which the type reads
as a unit variant. A shape which lost elements or a variant's data since the payload was written,
without a new schema version, leaves them unread, and so does `#[serde(other)]` where it takes a
variant with data. Where such a payload used to decode, the unread part was dropped. Inside a struct
or a sequence, it could also shift the values after it, so that a later field or element decoded as
`None`, as its default or as a wrong value. A struct with a `#[serde(flatten)]` field and a sequence
serialized without a known length are written with an indefinite length. Such a container can take
an unread part as entries or elements of its own, and then the payload still decodes.

An event which fails to decode fails every recovery, so the actor stops. Under `Restart` it stops
once the restart limit is reached. A snapshot which fails to decode is discarded, and recovery
replays in full. To recover a stream with unread parts, override `Versioned::decode` and decode the
shape the payload has where the current one fails. A type which leaves a part of what it writes
unread keeps writing such payloads until it changes, e.g. from a `#[serde(skip_deserializing)]`
field to a `#[serde(skip)]` one under a new schema version. Appended bytes can be removed in the
store, or cut off by a `Versioned::decode` override before it calls the codec. The documentation of
`Codec::decode` now says that an implementation fails unless the payload is exactly one value, so a
custom codec should refuse trailing bytes as well.
