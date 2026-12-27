use super::*;

/// OpenRouter sends an ordered sequence, not a dense array keyed by index.
/// Keep first-seen order even when indexed fragments arrive interleaved.
#[derive(Debug, Default)]
pub(super) struct Details {
    blocks: Vec<Value>,
    indexed: BTreeMap<u64, usize>,
    named: BTreeMap<String, usize>,
}

impl Details {
    pub(super) fn append(
        &mut self,
        delta: &[Value],
        budget: &mut Budget,
    ) -> Result<bool, WireError> {
        let mut progress = false;
        for (position, fragment) in delta.iter().enumerate() {
            let field = match fragment["type"].as_str() {
                Some("reasoning.text") => "text",
                Some("reasoning.summary") => "summary",
                Some("reasoning.encrypted") => "data",
                _ => continue,
            };
            let payload = parse::optional(fragment, field)?;
            let signature = parse::optional(fragment, "signature")?;
            if payload.is_none() && (field != "text" || signature.is_none()) {
                continue;
            }
            let index = (!fragment["index"].is_null())
                .then(|| index(fragment, "index"))
                .transpose()?;
            let id = parse::optional(fragment, "id")?;
            let format = parse::optional(fragment, "format")?;
            // Charge the entire fragment, including opaque extension fields, before cloning.
            budget.add(0, serialized_len(fragment)?)?;
            progress = true;
            let prior = index
                .and_then(|i| self.indexed.get(&i).copied())
                .or_else(|| id.and_then(|s| self.named.get(s).copied()))
                // Anonymous entries in one array are distinct blocks. Only a
                // following delta can continue the preceding anonymous block.
                .or_else(|| self.blocks.len().checked_sub(1).filter(|_| position == 0));
            // Encrypted entries are complete opaque blocks. Never concatenate two
            // ciphertexts or splice text from distinct identities or formats.
            let slot = if field != "data"
                && let Some(slot) = prior
                && let Some(block) = self.blocks.get_mut(slot)
                && block["type"] == fragment["type"]
                && compatible(block["index"].as_u64(), index)
                && compatible(block["id"].as_str(), id)
                && compatible(block["format"].as_str(), format)
            {
                for (key, value) in fragment.as_object().into_iter().flatten() {
                    if key == field && payload.is_none() {
                        continue;
                    }
                    match (&mut block[key], value) {
                        (Value::String(old), Value::String(s))
                            if key == field || key == "signature" =>
                        {
                            old.push_str(s)
                        }
                        (slot, _) if slot.is_null() || slot == "" => *slot = value.clone(),
                        _ => {}
                    }
                }
                slot
            } else {
                // OpenRouter can stream a standalone signature with null or
                // absent text. Replayed reasoning.text always needs a string.
                let missing = field == "text" && fragment.get("text").is_none();
                budget.add(1, if missing { ",\"text\":\"\"".len() } else { 0 })?;
                let mut block = fragment.clone();
                if payload.is_none() {
                    block["text"] = Value::String(String::new());
                }
                self.blocks.push(block);
                self.blocks.len() - 1
            };
            if let Some(index) = index {
                self.indexed.insert(index, slot);
            }
            if let Some(id) = id {
                self.named.insert(id.into(), slot);
            }
        }
        Ok(progress)
    }

    pub(super) fn finish(self, provider: Option<ProviderId>) -> Option<OpaqueSig> {
        let provider = provider?;
        (!self.blocks.is_empty()).then_some(OpaqueSig {
            provider,
            payload: Value::Array(self.blocks),
        })
    }
}

fn compatible<T: Eq>(a: Option<T>, b: Option<T>) -> bool {
    a.zip(b).is_none_or(|(a, b)| a == b)
}
