#[cfg(test)]
pub(crate) mod shapes;

use serde::de::DeserializeOwned;
use std::io;

pub(crate) const SCRATCH_LEN: usize = 4096;

pub(crate) fn take_from_bytes<T>(bytes: &[u8]) -> Result<(T, &[u8]), ciborium::de::Error<io::Error>>
where
    T: DeserializeOwned,
{
    // Ciborium visits text and bytes as a slice only if they fit the scratch buffer!
    let mut short_scratch;
    let mut long_scratch;
    let scratch = if bytes.len() <= SCRATCH_LEN {
        short_scratch = [0; SCRATCH_LEN];
        short_scratch.as_mut_slice()
    } else {
        long_scratch = vec![0; bytes.len()];
        long_scratch.as_mut_slice()
    };
    let mut rest = bytes;
    let value = ciborium::from_reader_with_buffer(&mut rest, scratch)?;
    Ok((value, rest))
}
