use super::inventory::{Inventory, InventoryEntry, Snapshot};
use super::parse::{
    lex_arguments, parse_document, quote_ssh_token, BlockKind, LineEnding, RawDocument,
    MAX_EDITABLE_DIRECTIVES, MAX_EDITABLE_LINE_BYTES,
};
use super::validation::{validate_free_option, validate_named};
use super::{ConfigError, Eligibility, EntryId, Field, FieldBlockReason, WriteBlock};
use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OccurrenceId(pub u64);

#[derive(Clone, PartialEq, Eq)]
pub struct FreeOption {
    pub id: Option<OccurrenceId>,
    pub keyword: String,
    pub value: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct EntryDraft {
    pub alias: String,
    pub host_name: Option<String>,
    pub user: Option<String>,
    pub port: Option<String>,
    pub identity_file: Option<String>,
    pub proxy_jump: Option<String>,
    pub options: Vec<FreeOption>,
    /// Reasons that a named field cannot be edited because its first occurrence has multiple
    /// arguments. The occurrence remains available as a free row.
    pub disabled_fields: Vec<(Field, FieldBlockReason)>,
}

impl std::fmt::Debug for FreeOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FreeOption")
            .field("id", &self.id)
            .field("keyword_len", &self.keyword.len())
            .field("value_len", &self.value.len())
            .finish()
    }
}

impl std::fmt::Debug for EntryDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn value_len(value: &Option<String>) -> Option<usize> {
            value.as_ref().map(String::len)
        }
        f.debug_struct("EntryDraft")
            .field("alias_len", &self.alias.len())
            .field("host_name_len", &value_len(&self.host_name))
            .field("user_len", &value_len(&self.user))
            .field("port_len", &value_len(&self.port))
            .field("identity_file_len", &value_len(&self.identity_file))
            .field("proxy_jump_len", &value_len(&self.proxy_jump))
            .field("options", &self.options)
            .field("disabled_fields", &self.disabled_fields)
            .finish()
    }
}

impl EntryDraft {
    pub fn new(alias: impl Into<String>) -> Self {
        Self {
            alias: alias.into(),
            host_name: None,
            user: None,
            port: None,
            identity_file: None,
            proxy_jump: None,
            options: Vec::new(),
            disabled_fields: Vec::new(),
        }
    }

    fn normalized(&self) -> Self {
        let mut draft = self.clone();
        for value in [
            &mut draft.host_name,
            &mut draft.user,
            &mut draft.port,
            &mut draft.identity_file,
            &mut draft.proxy_jump,
        ] {
            if value.as_deref() == Some("") {
                *value = None;
            }
        }
        draft
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let draft = self.normalized();
        super::validate_alias(&draft.alias)?;
        validate_named(Field::HostName, &draft.host_name)?;
        validate_named(Field::User, &draft.user)?;
        validate_named(Field::Port, &draft.port)?;
        validate_named(Field::IdentityFile, &draft.identity_file)?;
        validate_named(Field::ProxyJump, &draft.proxy_jump)?;
        for option in &draft.options {
            validate_free_option(&option.keyword, &option.value)?;
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Mutation {
    Add(EntryDraft),
    Update { id: EntryId, draft: EntryDraft },
    Delete { id: EntryId },
}

impl std::fmt::Debug for Mutation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Add(draft) => f.debug_tuple("Add").field(draft).finish(),
            Self::Update { id, draft } => f
                .debug_struct("Update")
                .field("id", id)
                .field("draft", draft)
                .finish(),
            Self::Delete { id } => f.debug_struct("Delete").field("id", id).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PreparedChange {
    pub snapshot: Snapshot,
    pub bytes: Vec<u8>,
    pub mutation: Mutation,
    pub changed: bool,
}

impl std::fmt::Debug for PreparedChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mutation = match &self.mutation {
            Mutation::Add(_) => "Add",
            Mutation::Update { .. } => "Update",
            Mutation::Delete { .. } => "Delete",
        };
        f.debug_struct("PreparedChange")
            .field("snapshot", &self.snapshot)
            .field("bytes_len", &self.bytes.len())
            .field("mutation_kind", &mutation)
            .field("changed", &self.changed)
            .finish()
    }
}

pub fn draft_for_entry(inventory: &Inventory, id: EntryId) -> Result<EntryDraft, ConfigError> {
    let entry = find_entry(inventory, id)?;
    if entry.provenance.file != inventory.main.path {
        return Err(ConfigError::ReadOnly(WriteBlock::IncludedFile));
    }
    let block = inventory
        .document
        .blocks
        .get(entry.block_index)
        .ok_or(ConfigError::StaleEntry)?;
    let mut draft = EntryDraft::new(entry.aliases.first().cloned().unwrap_or_default());
    let mut seen = [false; 5];
    for &di in block.directives.iter().skip(1) {
        let directive = &inventory.document.directives[di];
        let key = String::from_utf8_lossy(inventory.document.keyword(directive)).into_owned();
        let named = named_index(&key);
        let first_named = named.is_some_and(|index| !seen[index]);
        if let Some(index) = named {
            seen[index] = true;
        }
        let bind = named.filter(|_| {
            first_named
                && directive
                    .decoded_arguments
                    .as_ref()
                    .is_some_and(|args| args.len() == 1)
        });
        if let Some(index) = bind {
            set_named(
                &mut draft,
                index,
                directive
                    .decoded_arguments
                    .as_ref()
                    .map(|args| args[0].clone()),
            );
        } else {
            if let Some(index) = named.filter(|_| first_named) {
                draft
                    .disabled_fields
                    .push((field_for_index(index), FieldBlockReason::MultipleArguments));
            }
            draft.options.push(FreeOption {
                id: Some(OccurrenceId(directive.full.start as u64)),
                keyword: key,
                value: String::from_utf8_lossy(inventory.document.argument_bytes(directive))
                    .into_owned(),
            });
        }
    }
    Ok(draft)
}

pub fn prepare_change(
    snapshot: &Snapshot,
    inventory: &Inventory,
    mutation: Mutation,
) -> Result<PreparedChange, ConfigError> {
    prepare_change_inner(snapshot, inventory, mutation, false)
}

#[cfg(test)]
pub(crate) fn prepare_change_with_wrong_span(
    snapshot: &Snapshot,
    inventory: &Inventory,
    mutation: Mutation,
) -> Result<PreparedChange, ConfigError> {
    prepare_change_inner(snapshot, inventory, mutation, true)
}

fn prepare_change_inner(
    snapshot: &Snapshot,
    inventory: &Inventory,
    mutation: Mutation,
    wrong_span: bool,
) -> Result<PreparedChange, ConfigError> {
    if snapshot.home != inventory.main.home
        || snapshot.path != inventory.main.path
        || snapshot.generation != inventory.main.generation
        || snapshot.bytes != inventory.main.bytes
        || snapshot.existed != inventory.main.existed
    {
        return Err(ConfigError::SnapshotMismatch);
    }
    if !inventory.complete {
        return Err(ConfigError::IncompleteDiscovery);
    }
    if snapshot.eligibility != Eligibility::Editable {
        return Err(ConfigError::ReadOnly(match snapshot.eligibility {
            Eligibility::ReadOnly(reason) => reason,
            Eligibility::Editable => unreachable!(),
        }));
    }
    let bytes = match &mutation {
        Mutation::Add(draft) => {
            let draft = draft.normalized();
            if draft.options.iter().any(|option| option.id.is_some()) {
                return Err(ConfigError::OccurrenceIdNotAllowed);
            }
            draft.validate()?;
            if !inventory.add_allowed {
                return Err(if inventory.canonical_or_final {
                    ConfigError::CanonicalFinal
                } else {
                    ConfigError::IncompleteDiscovery
                });
            }
            if let Some(existing) = inventory.entries.iter().find(|e| {
                e.kind == super::InventoryKind::Host
                    && e.aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&draft.alias))
            }) {
                return Err(ConfigError::AliasExists {
                    alias: draft.alias.clone(),
                    provenance: existing.provenance.clone(),
                });
            }
            insert_entry(&inventory.document, &draft)
        }
        Mutation::Update { id, draft } => {
            super::validate_alias(&draft.alias)?;
            let entry = editable_entry(inventory, *id)?;
            let draft = normalize_update_against(inventory, entry, draft)?;
            validate_changed_named(inventory, entry, &draft)?;
            enforce_disabled_fields(&inventory.document, entry, &draft)?;
            validate_changed_options(&inventory.document, entry, &draft)?;
            let old_alias = entry.aliases.first().ok_or(ConfigError::StaleEntry)?;
            if !old_alias.eq(&draft.alias) {
                return Err(ConfigError::RenameNotAllowed);
            }
            patch_entry(&inventory.document, entry, &draft, wrong_span)?
        }
        Mutation::Delete { id } => {
            let entry = editable_entry(inventory, *id)?;
            let block = &inventory.document.blocks[entry.block_index];
            let mut out = inventory.document.bytes()[..block.start].to_vec();
            out.extend_from_slice(&inventory.document.bytes()[block.owned_end..]);
            out
        }
    };
    check_result_limits(&bytes)?;
    verify_prepared_change(inventory, &mutation, &bytes)?;
    Ok(PreparedChange {
        snapshot: snapshot.clone(),
        changed: bytes != snapshot.bytes,
        bytes,
        mutation,
    })
}

fn find_entry(inventory: &Inventory, id: EntryId) -> Result<&InventoryEntry, ConfigError> {
    if id.generation != inventory.main.generation {
        return Err(ConfigError::StaleEntry);
    }
    inventory
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or(ConfigError::StaleEntry)
}

fn editable_entry(inventory: &Inventory, id: EntryId) -> Result<&InventoryEntry, ConfigError> {
    let entry = find_entry(inventory, id)?;
    match entry.eligibility {
        Eligibility::Editable => Ok(entry),
        Eligibility::ReadOnly(reason) => Err(ConfigError::ReadOnly(reason)),
    }
}

fn normalize_update_against(
    inventory: &Inventory,
    entry: &InventoryEntry,
    draft: &EntryDraft,
) -> Result<EntryDraft, ConfigError> {
    let baseline = draft_for_entry(inventory, entry.id)?;
    let mut normalized = draft.clone();
    for (wanted, original) in [
        (&mut normalized.host_name, &baseline.host_name),
        (&mut normalized.user, &baseline.user),
        (&mut normalized.port, &baseline.port),
        (&mut normalized.identity_file, &baseline.identity_file),
        (&mut normalized.proxy_jump, &baseline.proxy_jump),
    ] {
        if wanted.as_deref() == Some("") && original.as_deref() != Some("") {
            *wanted = None;
        }
    }
    Ok(normalized)
}

fn validate_changed_named(
    inventory: &Inventory,
    entry: &InventoryEntry,
    draft: &EntryDraft,
) -> Result<(), ConfigError> {
    let baseline = draft_for_entry(inventory, entry.id)?;
    for (field, wanted, original) in [
        (Field::HostName, &draft.host_name, &baseline.host_name),
        (Field::User, &draft.user, &baseline.user),
        (Field::Port, &draft.port, &baseline.port),
        (
            Field::IdentityFile,
            &draft.identity_file,
            &baseline.identity_file,
        ),
        (Field::ProxyJump, &draft.proxy_jump, &baseline.proxy_jump),
    ] {
        if wanted != original {
            validate_named(field, wanted)?;
        }
    }
    Ok(())
}

fn enforce_disabled_fields(
    doc: &RawDocument,
    entry: &InventoryEntry,
    draft: &EntryDraft,
) -> Result<(), ConfigError> {
    let block = doc
        .blocks
        .get(entry.block_index)
        .ok_or(ConfigError::StaleEntry)?;
    let mut seen = [false; 5];
    for &di in block.directives.iter().skip(1) {
        let directive = &doc.directives[di];
        let Some(index) = named_index(&String::from_utf8_lossy(doc.keyword(directive))) else {
            continue;
        };
        if seen[index] {
            continue;
        }
        seen[index] = true;
        if directive
            .decoded_arguments
            .as_ref()
            .is_none_or(|args| args.len() != 1)
            && named_value(draft, index).is_some()
        {
            return Err(ConfigError::FieldDisabled {
                field: field_for_index(index),
            });
        }
    }
    Ok(())
}

fn validate_changed_options(
    doc: &RawDocument,
    entry: &InventoryEntry,
    draft: &EntryDraft,
) -> Result<(), ConfigError> {
    let block = doc
        .blocks
        .get(entry.block_index)
        .ok_or(ConfigError::StaleEntry)?;
    for option in &draft.options {
        let occurrence = option.id.and_then(|id| {
            block.directives.iter().find_map(|&di| {
                let directive = &doc.directives[di];
                (directive.full.start as u64 == id.0).then_some(directive)
            })
        });
        if option.id.is_some() && occurrence.is_none() {
            return Err(ConfigError::OccurrenceIdNotAllowed);
        }
        let unchanged = occurrence.is_some_and(|directive| {
            String::from_utf8_lossy(doc.keyword(directive)).eq_ignore_ascii_case(&option.keyword)
                && lex_arguments(option.value.as_bytes())
                    .zip(directive.decoded_arguments.as_ref())
                    .is_some_and(|(wanted, original)| wanted == *original)
        });
        if !unchanged {
            validate_free_option(&option.keyword, &option.value)?;
        }
    }
    Ok(())
}

fn named_index(key: &str) -> Option<usize> {
    ["hostname", "user", "port", "identityfile", "proxyjump"]
        .iter()
        .position(|name| key.eq_ignore_ascii_case(name))
}

fn field_for_index(index: usize) -> Field {
    match index {
        0 => Field::HostName,
        1 => Field::User,
        2 => Field::Port,
        3 => Field::IdentityFile,
        _ => Field::ProxyJump,
    }
}

fn set_named(draft: &mut EntryDraft, index: usize, value: Option<String>) {
    *match index {
        0 => &mut draft.host_name,
        1 => &mut draft.user,
        2 => &mut draft.port,
        3 => &mut draft.identity_file,
        _ => &mut draft.proxy_jump,
    } = value;
}

fn named_value(draft: &EntryDraft, index: usize) -> &Option<String> {
    match index {
        0 => &draft.host_name,
        1 => &draft.user,
        2 => &draft.port,
        3 => &draft.identity_file,
        _ => &draft.proxy_jump,
    }
}

fn patch_entry(
    doc: &RawDocument,
    entry: &InventoryEntry,
    draft: &EntryDraft,
    wrong_span: bool,
) -> Result<Vec<u8>, ConfigError> {
    let block = &doc.blocks[entry.block_index];
    if block.kind != BlockKind::Host {
        return Err(ConfigError::StaleEntry);
    }
    let names = ["HostName", "User", "Port", "IdentityFile", "ProxyJump"];
    let mut first_named: [Option<usize>; 5] = [None; 5];
    let mut seen_named = [false; 5];
    for &di in block.directives.iter().skip(1) {
        let d = &doc.directives[di];
        if let Some(index) = named_index(&String::from_utf8_lossy(doc.keyword(d))) {
            if !seen_named[index] {
                seen_named[index] = true;
                if d.decoded_arguments
                    .as_ref()
                    .is_some_and(|args| args.len() == 1)
                {
                    first_named[index] = Some(di);
                }
            }
        }
    }
    let mut replacements: Vec<(Range<usize>, Vec<u8>)> = Vec::new();
    let mut missing = Vec::new();
    for index in 0..5 {
        match (first_named[index], named_value(draft, index)) {
            (Some(di), Some(value)) => {
                let d = &doc.directives[di];
                let unchanged = d
                    .decoded_arguments
                    .as_ref()
                    .is_some_and(|args| args.len() == 1 && args[0] == *value);
                if !unchanged {
                    let mut range = d.argument.clone();
                    if wrong_span && range.start > d.keyword.end {
                        range.start -= 1;
                    }
                    replacements.push((range, quote_ssh_token(value).into_bytes()));
                }
            }
            (Some(di), None) => {
                let d = &doc.directives[di];
                let replacement = d.comment.as_ref().map_or_else(Vec::new, |comment| {
                    let mut v = doc.bytes()[d.indent.clone()].to_vec();
                    v.extend_from_slice(&doc.bytes()[comment.clone()]);
                    v.extend_from_slice(doc.lines[d.line].ending.bytes());
                    v
                });
                replacements.push((d.full.clone(), replacement));
            }
            (None, Some(value)) => {
                missing.push(format!("    {} {}", names[index], quote_ssh_token(value)))
            }
            (None, None) => {}
        }
    }

    let first_ids: Vec<u64> = first_named
        .iter()
        .flatten()
        .map(|&di| doc.directives[di].full.start as u64)
        .collect();
    let mut old_free = Vec::new();
    for &di in block.directives.iter().skip(1) {
        let d = &doc.directives[di];
        if !first_ids.contains(&(d.full.start as u64)) {
            old_free.push(di);
        }
    }
    let wanted_old: Vec<_> = draft
        .options
        .iter()
        .filter_map(|o| o.id.map(|id| (id, o)))
        .collect();
    for di in old_free {
        let d = &doc.directives[di];
        match wanted_old
            .iter()
            .find(|(id, _)| id.0 == d.full.start as u64)
        {
            Some((_, option)) => {
                if !String::from_utf8_lossy(doc.keyword(d)).eq_ignore_ascii_case(&option.keyword) {
                    replacements.push((d.keyword.clone(), option.keyword.as_bytes().to_vec()));
                }
                let unchanged = lex_arguments(option.value.as_bytes())
                    .zip(d.decoded_arguments.as_ref())
                    .is_some_and(|(wanted, original)| wanted == *original);
                if !unchanged {
                    let mut value = option.value.as_bytes().to_vec();
                    let has_retained_separator = d.argument.end < doc.lines[d.line].content.end;
                    if has_retained_separator
                        && value
                            .iter()
                            .rev()
                            .take_while(|byte| **byte == b'\\')
                            .count()
                            % 2
                            == 1
                    {
                        value.push(b'\\');
                    }
                    replacements.push((d.argument.clone(), value));
                }
            }
            None => replacements.push((d.full.clone(), Vec::new())),
        }
    }
    let new_free: Vec<String> = draft
        .options
        .iter()
        .filter(|o| o.id.is_none() && !(o.keyword.is_empty() && o.value.is_empty()))
        .map(|o| format!("    {} {}", o.keyword, o.value))
        .collect();

    let ending = block
        .header
        .map(|h| doc.lines[doc.directives[h].line].ending)
        .filter(|e| *e != LineEnding::None)
        .unwrap_or_else(|| doc.first_ending());
    if !missing.is_empty() {
        let header = &doc.directives[block.header.unwrap()];
        let at = header.full.end;
        let mut text = Vec::new();
        if doc.lines[header.line].ending == LineEnding::None {
            text.extend_from_slice(ending.bytes());
        }
        let final_unterminated = block.owned_end == block.end
            && block.end == doc.bytes().len()
            && doc
                .lines
                .last()
                .is_some_and(|line| line.ending == LineEnding::None);
        for (n, line) in missing.iter().enumerate() {
            text.extend_from_slice(line.as_bytes());
            if n + 1 < missing.len() || block.owned_end > at || !final_unterminated {
                text.extend_from_slice(ending.bytes());
            }
        }
        replacements.push((at..at, text));
    }
    if !new_free.is_empty() {
        let at = block.owned_end;
        let previous_terminated =
            at == 0 || matches!(doc.bytes().get(at.wrapping_sub(1)), Some(b'\n'));
        let final_unterminated = block.end == doc.bytes().len()
            && block.owned_end == block.end
            && doc
                .lines
                .last()
                .is_some_and(|l| l.ending == LineEnding::None);
        let mut text = Vec::new();
        if !previous_terminated {
            text.extend_from_slice(ending.bytes());
        }
        for (n, line) in new_free.iter().enumerate() {
            text.extend_from_slice(line.as_bytes());
            if n + 1 < new_free.len() || !final_unterminated {
                text.extend_from_slice(ending.bytes());
            }
        }
        replacements.push((at..at, text));
    }
    let suffix_len = doc.bytes().len() - block.owned_end;
    let final_unterminated = doc
        .lines
        .iter()
        .find(|line| line.terminator.end == block.owned_end)
        .is_some_and(|line| line.ending == LineEnding::None);
    let mut out = apply_replacements(doc.bytes(), replacements)?;
    if final_unterminated {
        let suffix_start = out.len().saturating_sub(suffix_len);
        if out
            .get(..suffix_start)
            .is_some_and(|prefix| prefix.ends_with(b"\r\n"))
        {
            out.drain(suffix_start - 2..suffix_start);
        } else if out
            .get(..suffix_start)
            .is_some_and(|prefix| prefix.ends_with(b"\n"))
        {
            out.remove(suffix_start - 1);
        }
    }
    Ok(out)
}

fn apply_replacements(
    bytes: &[u8],
    mut replacements: Vec<(Range<usize>, Vec<u8>)>,
) -> Result<Vec<u8>, ConfigError> {
    replacements.sort_by_key(|(range, _)| (range.start, range.end));
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    for (range, value) in replacements {
        if range.start < at || range.end < range.start || range.end > bytes.len() {
            return Err(ConfigError::StaleEntry);
        }
        out.extend_from_slice(&bytes[at..range.start]);
        out.extend_from_slice(&value);
        at = range.end;
    }
    out.extend_from_slice(&bytes[at..]);
    Ok(out)
}

fn insert_entry(doc: &RawDocument, draft: &EntryDraft) -> Vec<u8> {
    let ending = doc.first_ending();
    let at = insertion_point(doc);
    let mut block = Vec::new();
    let mut lines = vec![format!("Host {}", draft.alias)];
    for (key, value) in [
        ("HostName", &draft.host_name),
        ("User", &draft.user),
        ("Port", &draft.port),
        ("IdentityFile", &draft.identity_file),
        ("ProxyJump", &draft.proxy_jump),
    ] {
        if let Some(value) = value {
            lines.push(format!("    {key} {}", quote_ssh_token(value)));
        }
    }
    for option in &draft.options {
        if !(option.keyword.is_empty() && option.value.is_empty()) {
            lines.push(format!("    {} {}", option.keyword, option.value));
        }
    }
    for line in lines {
        block.extend_from_slice(line.as_bytes());
        block.extend_from_slice(ending.bytes());
    }
    let first = doc.directives.first();
    if first.is_some_and(|d| {
        !doc.keyword(d).eq_ignore_ascii_case(b"host")
            && !doc.keyword(d).eq_ignore_ascii_case(b"match")
    }) {
        block.extend_from_slice(b"Host *");
        block.extend_from_slice(ending.bytes());
    }
    let mut out = doc.bytes()[..at].to_vec();
    out.extend_from_slice(&block);
    out.extend_from_slice(&doc.bytes()[at..]);
    out
}

fn verify_prepared_change(
    inventory: &Inventory,
    mutation: &Mutation,
    bytes: &[u8],
) -> Result<(), ConfigError> {
    let original = &inventory.document;
    let parsed = parse_document(bytes);
    if !parsed.reliable {
        return Err(ConfigError::InternalConsistency);
    }
    match mutation {
        Mutation::Add(draft) => {
            let draft = draft.normalized();
            let at = insertion_point(original);
            let inserted = bytes
                .len()
                .checked_sub(original.bytes().len())
                .ok_or(ConfigError::InternalConsistency)?;
            if bytes.get(..at) != original.bytes().get(..at)
                || bytes.get(at + inserted..) != original.bytes().get(at..)
                || bytes.get(at..at + inserted)
                    != Some(expected_addition(original, &draft).as_slice())
            {
                return Err(ConfigError::InternalConsistency);
            }
            let block = parsed
                .blocks
                .iter()
                .find(|block| block.start == at && block.kind == BlockKind::Host)
                .ok_or(ConfigError::InternalConsistency)?;
            verify_target_semantics(None, &parsed, block, &draft)?;
        }
        Mutation::Update { id, draft } => {
            let entry = find_entry(inventory, *id)?;
            let old = original
                .blocks
                .get(entry.block_index)
                .ok_or(ConfigError::InternalConsistency)?;
            let new = parsed
                .blocks
                .get(entry.block_index)
                .ok_or(ConfigError::InternalConsistency)?;
            let delta = isize::try_from(bytes.len())
                .ok()
                .and_then(|new_len| {
                    isize::try_from(original.bytes().len())
                        .ok()
                        .and_then(|old_len| new_len.checked_sub(old_len))
                })
                .ok_or(ConfigError::InternalConsistency)?;
            let translated_owned_end = old
                .owned_end
                .checked_add_signed(delta)
                .ok_or(ConfigError::InternalConsistency)?;
            // The target must still start where it did: directives slipped in before its header
            // would otherwise join the preceding block unnoticed.
            if parsed.blocks.len() != original.blocks.len()
                || new.start != old.start
                || bytes.get(..old.start) != original.bytes().get(..old.start)
                || bytes.get(translated_owned_end..) != original.bytes().get(old.owned_end..)
                || !non_target_blocks_correspond(
                    original,
                    &parsed,
                    entry.block_index,
                    old.owned_end,
                    delta,
                )
            {
                return Err(ConfigError::InternalConsistency);
            }
            let draft = normalize_update_against(inventory, entry, draft)?;
            verify_target_semantics(Some((original, old)), &parsed, new, &draft)?;
        }
        Mutation::Delete { id } => {
            let entry = find_entry(inventory, *id)?;
            let target = original
                .blocks
                .get(entry.block_index)
                .ok_or(ConfigError::InternalConsistency)?;
            let mut expected = original.bytes()[..target.start].to_vec();
            expected.extend_from_slice(&original.bytes()[target.owned_end..]);
            if bytes != expected || parsed.blocks.len() + 1 != original.blocks.len() {
                return Err(ConfigError::InternalConsistency);
            }
        }
    }
    Ok(())
}

fn non_target_blocks_correspond(
    original: &RawDocument,
    parsed: &RawDocument,
    target_index: usize,
    original_owned_end: usize,
    delta: isize,
) -> bool {
    original
        .blocks
        .iter()
        .zip(&parsed.blocks)
        .enumerate()
        .all(|(index, (old, new))| {
            if index == target_index {
                return true;
            }
            let expected_start = if old.start >= original_owned_end {
                old.start.checked_add_signed(delta)
            } else {
                Some(old.start)
            };
            expected_start == Some(new.start)
                && old.kind == new.kind
                && block_header_bytes(original, old) == block_header_bytes(parsed, new)
                && block_names(original, old) == block_names(parsed, new)
        })
}

fn block_header_bytes<'a>(doc: &'a RawDocument, block: &super::parse::Block) -> Option<&'a [u8]> {
    block
        .header
        .and_then(|index| doc.directives.get(index))
        .map(|header| &doc.bytes()[header.full.clone()])
}

fn block_names<'a>(doc: &'a RawDocument, block: &super::parse::Block) -> Option<&'a [String]> {
    block
        .header
        .and_then(|index| doc.directives.get(index))
        .and_then(|header| header.decoded_arguments.as_deref())
}

fn expected_addition(doc: &RawDocument, draft: &EntryDraft) -> Vec<u8> {
    let ending = doc.first_ending();
    let mut addition = Vec::new();
    let mut push_line = |line: &str| {
        addition.extend_from_slice(line.as_bytes());
        addition.extend_from_slice(ending.bytes());
    };
    push_line(&format!("Host {}", draft.alias));
    for (keyword, value) in [
        ("HostName", &draft.host_name),
        ("User", &draft.user),
        ("Port", &draft.port),
        ("IdentityFile", &draft.identity_file),
        ("ProxyJump", &draft.proxy_jump),
    ] {
        if let Some(value) = value {
            push_line(&format!("    {keyword} {}", quote_ssh_token(value)));
        }
    }
    for option in &draft.options {
        if !(option.keyword.is_empty() && option.value.is_empty()) {
            push_line(&format!("    {} {}", option.keyword, option.value));
        }
    }
    if doc.directives.first().is_some_and(|directive| {
        !doc.keyword(directive).eq_ignore_ascii_case(b"host")
            && !doc.keyword(directive).eq_ignore_ascii_case(b"match")
    }) {
        push_line("Host *");
    }
    addition
}

#[cfg(test)]
pub(crate) fn verify_prepared_change_for_test(
    inventory: &Inventory,
    mutation: &Mutation,
    bytes: &[u8],
) -> Result<(), ConfigError> {
    verify_prepared_change(inventory, mutation, bytes)
}

fn verify_target_semantics(
    original: Option<(&RawDocument, &super::parse::Block)>,
    parsed: &RawDocument,
    block: &super::parse::Block,
    draft: &EntryDraft,
) -> Result<(), ConfigError> {
    let header = block
        .header
        .and_then(|di| parsed.directives.get(di))
        .ok_or(ConfigError::InternalConsistency)?;
    if !parsed.keyword(header).eq_ignore_ascii_case(b"host")
        || header.decoded_arguments.as_deref() != Some(std::slice::from_ref(&draft.alias))
    {
        return Err(ConfigError::InternalConsistency);
    }
    let actual: Vec<(String, Vec<String>)> = block
        .directives
        .iter()
        .skip(1)
        .map(|&di| {
            let directive = &parsed.directives[di];
            (
                String::from_utf8_lossy(parsed.keyword(directive)).to_ascii_lowercase(),
                directive.decoded_arguments.clone().unwrap_or_default(),
            )
        })
        .collect();
    let mut expected = Vec::new();
    if let Some((old_doc, old_block)) = original {
        let mut first_named: [Option<usize>; 5] = [None; 5];
        let mut seen = [false; 5];
        for &di in old_block.directives.iter().skip(1) {
            let directive = &old_doc.directives[di];
            if let Some(index) = named_index(&String::from_utf8_lossy(old_doc.keyword(directive))) {
                if !seen[index] {
                    seen[index] = true;
                    if directive
                        .decoded_arguments
                        .as_ref()
                        .is_some_and(|args| args.len() == 1)
                    {
                        first_named[index] = Some(di);
                    }
                }
            }
        }
        for index in 0..5 {
            if first_named[index].is_none() {
                if let Some(value) = named_value(draft, index) {
                    expected.push((
                        ["hostname", "user", "port", "identityfile", "proxyjump"][index]
                            .to_string(),
                        vec![value.clone()],
                    ));
                }
            }
        }
        for &di in old_block.directives.iter().skip(1) {
            if let Some(index) = first_named.iter().position(|item| *item == Some(di)) {
                if let Some(value) = named_value(draft, index) {
                    expected.push((
                        String::from_utf8_lossy(old_doc.keyword(&old_doc.directives[di]))
                            .to_ascii_lowercase(),
                        vec![value.clone()],
                    ));
                }
            } else if let Some(option) = draft.options.iter().find(|option| {
                option.id == Some(OccurrenceId(old_doc.directives[di].full.start as u64))
            }) {
                expected.push((
                    option.keyword.to_ascii_lowercase(),
                    lex_arguments(option.value.as_bytes())
                        .ok_or(ConfigError::InternalConsistency)?,
                ));
            }
        }
    } else {
        for (index, key) in ["hostname", "user", "port", "identityfile", "proxyjump"]
            .iter()
            .enumerate()
        {
            if let Some(value) = named_value(draft, index) {
                expected.push(((*key).to_string(), vec![value.clone()]));
            }
        }
    }
    for option in draft.options.iter().filter(|option| option.id.is_none()) {
        if !(option.keyword.is_empty() && option.value.is_empty()) {
            expected.push((
                option.keyword.to_ascii_lowercase(),
                lex_arguments(option.value.as_bytes()).ok_or(ConfigError::InternalConsistency)?,
            ));
        }
    }
    if actual != expected {
        return Err(ConfigError::InternalConsistency);
    }
    Ok(())
}

fn check_result_limits(bytes: &[u8]) -> Result<(), ConfigError> {
    if bytes.len() > 1 << 20 {
        return Err(ConfigError::LimitsExceeded);
    }
    let doc = parse_document(bytes);
    if doc
        .lines
        .iter()
        .any(|line| line.content.len() > MAX_EDITABLE_LINE_BYTES)
        || doc
            .blocks
            .iter()
            .any(|block| block.directives.len() > MAX_EDITABLE_DIRECTIVES)
    {
        return Err(ConfigError::LimitsExceeded);
    }
    Ok(())
}

fn insertion_point(doc: &RawDocument) -> usize {
    let mut at = doc.bom_len;
    for line in &doc.lines {
        let text = &doc.bytes()[line.content.clone()];
        let trim = text.iter().position(|b| !b.is_ascii_whitespace());
        let trivia = trim.is_none() || trim.is_some_and(|i| text[i] == b'#');
        if trivia && line.ending != LineEnding::None {
            at = line.terminator.end;
        } else {
            break;
        }
    }
    at
}
