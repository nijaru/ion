use super::protocol;
use crate::WireError;

pub(super) const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_PARTS: usize = 4096;

#[derive(Debug, Default)]
pub(super) struct Budget {
    bytes: usize,
    parts: usize,
    metadata: usize,
}

impl Budget {
    pub(super) fn add(&mut self, parts: usize, bytes: usize) -> Result<(), WireError> {
        self.bytes = self.bytes.saturating_add(bytes);
        self.parts = self.parts.saturating_add(parts);
        if self.parts > MAX_PARTS || self.bytes > MAX_BYTES {
            return Err(protocol("assembled response exceeds 16 MiB or 4096 parts"));
        }
        Ok(())
    }
    pub(super) fn metadata(&mut self, bytes: usize) -> Result<(), WireError> {
        self.metadata = self.metadata.saturating_add(bytes);
        if self.metadata > MAX_BYTES {
            return Err(protocol("assembled response metadata exceeds 16 MiB"));
        }
        Ok(())
    }

    /// Optional identity fields may arrive late or repeat, but never change.
    pub(super) fn bind(
        &mut self,
        slot: &mut Option<String>,
        packet: &serde_json::Value,
        key: &str,
    ) -> Result<(), WireError> {
        if packet[key].is_null() || packet[key] == "" {
            return Ok(());
        }
        let value = super::field(packet, key)?;
        match slot {
            Some(prior) if prior != value => {
                return Err(protocol(format!("{key} changed during stream")));
            }
            Some(_) => {}
            None => {
                self.metadata(value.len())?;
                *slot = Some(value.into());
            }
        }
        Ok(())
    }

    pub(super) fn release_bytes(&mut self, bytes: usize) {
        self.bytes -= bytes;
    }
}

pub(super) fn serialized_len(val: &serde_json::Value) -> Result<usize, WireError> {
    crate::json_len(val).map_err(|err| protocol(err.to_string()))
}
