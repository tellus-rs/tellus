### The cluster can encode payloads as CBOR

`cluster::codec::Codec` has a second variant, `Codec::Cbor`, chosen in a config file as
`codec: cbor`. CBOR writes the name of every named field and every enum variant into the payload,
so a shape changed without a `Schema::VERSION` bump decodes correctly or fails to decode in more
cases than under postcard. It is a safety net, not a replacement for the bump: every change to a
shape still bumps `VERSION`, under either codec.
[Rolling upgrades](https://github.com/tellus-rs/tellus/blob/main/docs/cluster.md#rolling-upgrades)
lists what CBOR catches and what it does not. CBOR reads `Some(None)`, `Some(())` and `Some` of a
unit struct back as `None`, where postcard keeps them. The names make payloads larger, so postcard
stays the default.

Every node of a cluster uses the same codec, and a node of another codec is refused at the
handshake. Switching a cluster to CBOR, or back, hence takes stopping every node and starting them
all with the new codec, not a rolling upgrade.

A `match` on `Codec` needs an arm for `Codec::Cbor`.
