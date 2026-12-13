use super::SaveOutcome;
use crate::ssh_config::{ConfigError, PreparedChange};

pub(super) fn save<F>(_prepared: PreparedChange, _admission: F) -> Result<SaveOutcome, ConfigError>
where
    F: FnOnce() -> Result<(), ConfigError>,
{
    // Unit 1c supplies the handle-relative security-descriptor backend. Refuse before touching
    // either the destination or its parent in this unit.
    Err(ConfigError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh_config::{Eligibility, Mutation, Snapshot};

    #[test]
    fn stub_refuses_without_touching_disk() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".ssh").join("config");
        let prepared = PreparedChange {
            snapshot: Snapshot {
                home: home.path().to_path_buf(),
                path: path.clone(),
                existed: false,
                bytes: Vec::new(),
                generation: 0,
                eligibility: Eligibility::Editable,
                dependency_states: Vec::new(),
                dependency_probes: Vec::new(),
            },
            bytes: b"Host dev\n".to_vec(),
            mutation: Mutation::Add(crate::ssh_config::EntryDraft::new("dev")),
            changed: true,
        };
        assert!(matches!(
            crate::ssh_config::save_checked(prepared.clone(), || Ok(())),
            Err(ConfigError::Unsupported)
        ));
        let mut no_op = prepared;
        no_op.changed = false;
        no_op.bytes.clear();
        assert!(matches!(
            crate::ssh_config::save_checked(no_op, || Ok(())),
            Err(ConfigError::Unsupported)
        ));
        assert!(!path.exists());
        assert!(!home.path().join(".ssh").exists());
    }
}
