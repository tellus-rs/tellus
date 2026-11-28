### Error matching across Cargo feature sets

Cargo compiles tellus once per build with the features of every crate in it. A variant which
existed only under a feature therefore broke an exhaustive match in a crate built without that
feature as soon as another crate of the same build turned the feature on.

`AskError` is now `#[non_exhaustive]`. Its variants `NotEncodable`, `TooLarge` and
`EndpointNotStarted` still exist only with `cluster`, so a match on `AskError` needs a wildcard arm.
`AskError` is `UnwindSafe` and `RefUnwindSafe` only in a build without `cluster`, since
`NotEncodable` holds a boxed error.

`QuicTransportError::DevCertificate` is gone. `QuicTransport::dev` returns the new
`DevTransportError` instead, which exists only with `cluster-dev`: `Certificate` holds what was
`DevCertificate`, and `Transport` holds every other `QuicTransportError`. Code which matched on
the result of `QuicTransport::dev` matches on `DevTransportError` instead. Code which looks for a
`QuicTransportError` in an error's source chain still finds it there.
