#[cfg(feature = "cluster")]
use crate::cluster::codec::Codec;
#[cfg(all(feature = "cluster", feature = "persistence"))]
use crate::{Cbor, Codec as _};
#[cfg(feature = "cluster")]
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Shapes<T> {
    plain: Plain<T>,
    adjacently_tagged: AdjacentlyTagged<T>,
    internally_tagged: InternallyTagged<T>,
    untagged: Untagged<T>,
    flattened: Flattened<T>,
}

impl<T> Shapes<T> {
    pub(crate) fn new<F>(value: F) -> Self
    where
        F: Fn() -> T,
    {
        Self {
            plain: Plain { value: value() },
            adjacently_tagged: AdjacentlyTagged::Value(value()),
            internally_tagged: InternallyTagged::new(value()),
            untagged: Untagged::new(value()),
            flattened: Flattened::new(value()),
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub(crate) enum InternallyTagged<T> {
    Value { value: T },
}

impl<T> InternallyTagged<T> {
    pub(crate) fn new(value: T) -> Self {
        Self::Value { value }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Untagged<T> {
    Value { value: T },
}

impl<T> Untagged<T> {
    pub(crate) fn new(value: T) -> Self {
        Self::Value { value }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Flattened<T> {
    #[serde(flatten)]
    plain: Plain<T>,
}

impl<T> Flattened<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            plain: Plain { value },
        }
    }
}

#[cfg(feature = "cluster")]
pub(crate) fn decoded_under_cbor<T, F>(value: F) -> Vec<Shapes<T>>
where
    T: Serialize + DeserializeOwned,
    F: Fn() -> T,
{
    let cluster_payload = Codec::Cbor
        .encode(&Shapes::new(&value))
        .expect("the cluster's codec encodes");
    #[cfg(feature = "persistence")]
    let persistence_payload = Cbor
        .encode(&Shapes::new(&value))
        .expect("the codec of persistence encodes");
    Vec::from([
        Codec::Cbor
            .decode(&cluster_payload)
            .expect("the cluster's codec decodes"),
        #[cfg(feature = "persistence")]
        Cbor.decode(&persistence_payload)
            .expect("the codec of persistence decodes"),
    ])
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Plain<T> {
    value: T,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "content")]
enum AdjacentlyTagged<T> {
    Value(T),
}
