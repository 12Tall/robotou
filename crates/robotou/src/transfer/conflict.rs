use robotou_core::{
    TransferCollisionPolicy, TransferConflict, TransferConflictDecision,
    TransferConflictGeneration, TransferConflictId, TransferConflictRef, TransferConflictReply,
    TransferJobRef, TransferTargetVersion,
};

pub(crate) trait ConflictDecisionChannel {
    fn decide(&mut self, conflict: &TransferConflict) -> Option<TransferConflictReply>;

    fn progress(
        &mut self,
        _current: Option<robotou_core::TransferPath>,
        _current_size: Option<u64>,
        _counts: robotou_core::TransferCounts,
        _completed_bytes: u64,
    ) {
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConflictAction {
    Overwrite(TransferTargetVersion),
    MergeDirectory,
    Skip,
    Cancel,
    RejectedReply,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ApplyAll {
    Overwrite,
    Skip,
}

pub(crate) struct ConflictPolicy {
    job: TransferJobRef,
    apply_all: Option<ApplyAll>,
    next_id: u64,
    generation: u64,
}

impl ConflictPolicy {
    pub fn new(job: TransferJobRef, initial: TransferCollisionPolicy) -> Self {
        Self {
            job,
            apply_all: match initial {
                TransferCollisionPolicy::Ask => None,
                TransferCollisionPolicy::OverwriteExisting => Some(ApplyAll::Overwrite),
            },
            next_id: 1,
            generation: 1,
        }
    }

    pub fn resolve(
        &mut self,
        mut conflict: TransferConflict,
        channel: &mut dyn ConflictDecisionChannel,
        force_prompt: bool,
    ) -> ConflictAction {
        if !force_prompt {
            match self.apply_all {
                Some(ApplyAll::Skip)
                    if conflict.overwrite_allowed
                        && conflict.target_kind
                            == robotou_core::TransferTargetKind::RegularFile =>
                {
                    return ConflictAction::Skip
                }
                Some(ApplyAll::Overwrite) if conflict.overwrite_allowed => {
                    return match (conflict.target_kind, conflict.observed_version) {
                        (robotou_core::TransferTargetKind::Directory, None) => {
                            ConflictAction::MergeDirectory
                        }
                        (_, Some(version)) => ConflictAction::Overwrite(version),
                        _ => ConflictAction::Skip,
                    };
                }
                _ => {}
            }
        }
        conflict.job = self.job;
        conflict.conflict = TransferConflictRef {
            id: TransferConflictId(self.next_id),
            generation: TransferConflictGeneration(self.generation),
        };
        self.next_id += 1;
        let Some(reply) = channel.decide(&conflict) else {
            return ConflictAction::Cancel;
        };
        if reply.job != self.job || reply.conflict != conflict.conflict {
            return ConflictAction::RejectedReply;
        }
        match reply.decision {
            TransferConflictDecision::Cancel => ConflictAction::Cancel,
            TransferConflictDecision::Skip => {
                if reply.apply_to_all {
                    self.apply_all = Some(ApplyAll::Skip);
                }
                ConflictAction::Skip
            }
            TransferConflictDecision::Overwrite => {
                if !conflict.overwrite_allowed {
                    return ConflictAction::Skip;
                }
                if reply.apply_to_all {
                    self.apply_all = Some(ApplyAll::Overwrite);
                }
                match (conflict.target_kind, conflict.observed_version) {
                    (robotou_core::TransferTargetKind::Directory, None) => {
                        ConflictAction::MergeDirectory
                    }
                    (_, Some(version)) => ConflictAction::Overwrite(version),
                    _ => ConflictAction::Skip,
                }
            }
        }
    }

    pub fn invalidate_prompt(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::{TransferJobGeneration, TransferJobId, TransferPath, TransferTargetKind};
    use std::path::PathBuf;

    fn job(id: u64) -> TransferJobRef {
        TransferJobRef {
            id: TransferJobId(id),
            generation: TransferJobGeneration(1),
        }
    }
    fn version(hash: u64) -> TransferTargetVersion {
        TransferTargetVersion {
            size: 4,
            modified_ns: Some(1),
            content_hash: Some(hash),
        }
    }
    fn conflict(allowed: bool, observed: Option<TransferTargetVersion>) -> TransferConflict {
        TransferConflict {
            job: job(0),
            conflict: TransferConflictRef {
                id: TransferConflictId(0),
                generation: TransferConflictGeneration(0),
            },
            source: TransferPath::Local(PathBuf::from("from")),
            target: TransferPath::Local(PathBuf::from("to")),
            target_kind: TransferTargetKind::RegularFile,
            observed_version: observed,
            overwrite_allowed: allowed,
        }
    }

    struct Reply {
        decision: TransferConflictDecision,
        all: bool,
        wrong_job: bool,
    }
    impl ConflictDecisionChannel for Reply {
        fn decide(&mut self, conflict: &TransferConflict) -> Option<TransferConflictReply> {
            Some(TransferConflictReply {
                job: if self.wrong_job {
                    job(99)
                } else {
                    conflict.job
                },
                conflict: conflict.conflict,
                decision: self.decision,
                apply_to_all: self.all,
            })
        }
    }

    #[test]
    fn overwrite_skip_cancel_and_apply_all_are_job_local() {
        for (decision, all, expected) in [
            (
                TransferConflictDecision::Overwrite,
                false,
                ConflictAction::Overwrite(version(1)),
            ),
            (TransferConflictDecision::Skip, false, ConflictAction::Skip),
            (
                TransferConflictDecision::Cancel,
                true,
                ConflictAction::Cancel,
            ),
        ] {
            let mut policy = ConflictPolicy::new(job(1), TransferCollisionPolicy::Ask);
            let action = policy.resolve(
                conflict(true, Some(version(1))),
                &mut Reply {
                    decision,
                    all,
                    wrong_job: false,
                },
                false,
            );
            assert_eq!(action, expected);
        }
        let mut policy = ConflictPolicy::new(job(1), TransferCollisionPolicy::Ask);
        policy.resolve(
            conflict(true, Some(version(1))),
            &mut Reply {
                decision: TransferConflictDecision::Skip,
                all: true,
                wrong_job: false,
            },
            false,
        );
        let mut panic_reply = Reply {
            decision: TransferConflictDecision::Cancel,
            all: false,
            wrong_job: true,
        };
        assert_eq!(
            policy.resolve(conflict(true, Some(version(2))), &mut panic_reply, false),
            ConflictAction::Skip
        );
        let mut overwrite_all = ConflictPolicy::new(job(3), TransferCollisionPolicy::Ask);
        assert_eq!(
            overwrite_all.resolve(
                conflict(true, Some(version(1))),
                &mut Reply {
                    decision: TransferConflictDecision::Overwrite,
                    all: true,
                    wrong_job: false,
                },
                false,
            ),
            ConflictAction::Overwrite(version(1))
        );
        assert_eq!(
            overwrite_all.resolve(conflict(true, Some(version(2))), &mut panic_reply, false),
            ConflictAction::Overwrite(version(2))
        );
        let mut new_job = ConflictPolicy::new(job(2), TransferCollisionPolicy::Ask);
        assert_eq!(
            new_job.resolve(conflict(true, Some(version(2))), &mut panic_reply, false),
            ConflictAction::RejectedReply
        );
    }

    #[test]
    fn directory_overwrite_authorizes_merge_without_a_file_version() {
        let mut directory = conflict(true, None);
        directory.target_kind = TransferTargetKind::Directory;
        let mut policy = ConflictPolicy::new(job(1), TransferCollisionPolicy::Ask);
        assert_eq!(
            policy.resolve(
                directory,
                &mut Reply {
                    decision: TransferConflictDecision::Overwrite,
                    all: false,
                    wrong_job: false,
                },
                true,
            ),
            ConflictAction::MergeDirectory
        );
    }

    #[test]
    fn changed_target_forces_reprompt_and_version_binding() {
        let mut policy = ConflictPolicy::new(job(1), TransferCollisionPolicy::OverwriteExisting);
        assert_eq!(
            policy.resolve(
                conflict(true, Some(version(2))),
                &mut Reply {
                    decision: TransferConflictDecision::Cancel,
                    all: false,
                    wrong_job: false
                },
                false,
            ),
            ConflictAction::Overwrite(version(2))
        );
        assert_eq!(
            policy.resolve(
                conflict(true, Some(version(3))),
                &mut Reply {
                    decision: TransferConflictDecision::Skip,
                    all: false,
                    wrong_job: false
                },
                true,
            ),
            ConflictAction::Skip
        );
    }

    #[test]
    fn overwrite_is_disabled_for_mismatch_dirty_or_protected_targets() {
        let mut policy = ConflictPolicy::new(job(1), TransferCollisionPolicy::OverwriteExisting);
        assert_eq!(
            policy.resolve(
                conflict(false, Some(version(1))),
                &mut Reply {
                    decision: TransferConflictDecision::Overwrite,
                    all: true,
                    wrong_job: false
                },
                false,
            ),
            ConflictAction::Skip
        );
        assert_eq!(
            policy.resolve(
                conflict(true, None),
                &mut Reply {
                    decision: TransferConflictDecision::Overwrite,
                    all: true,
                    wrong_job: false
                },
                false,
            ),
            ConflictAction::Skip
        );

        let mut skip_all = ConflictPolicy::new(job(2), TransferCollisionPolicy::Ask);
        assert_eq!(
            skip_all.resolve(
                conflict(true, Some(version(1))),
                &mut Reply {
                    decision: TransferConflictDecision::Skip,
                    all: true,
                    wrong_job: false,
                },
                false,
            ),
            ConflictAction::Skip
        );
        assert_eq!(
            skip_all.resolve(
                conflict(false, Some(version(2))),
                &mut Reply {
                    decision: TransferConflictDecision::Cancel,
                    all: false,
                    wrong_job: false,
                },
                false,
            ),
            ConflictAction::Cancel,
            "apply-all skip does not bypass protected or dirty targets"
        );
    }

    struct StaleReply;
    impl ConflictDecisionChannel for StaleReply {
        fn decide(&mut self, conflict: &TransferConflict) -> Option<TransferConflictReply> {
            Some(TransferConflictReply {
                job: conflict.job,
                conflict: TransferConflictRef {
                    id: conflict.conflict.id,
                    generation: TransferConflictGeneration(
                        conflict.conflict.generation.0.saturating_sub(1),
                    ),
                },
                decision: TransferConflictDecision::Skip,
                apply_to_all: false,
            })
        }
    }

    #[test]
    fn wrong_job_and_stale_conflict_replies_are_rejected_and_cancel_never_applies_all() {
        let mut policy = ConflictPolicy::new(job(1), TransferCollisionPolicy::Ask);
        assert_eq!(
            policy.resolve(
                conflict(true, Some(version(1))),
                &mut Reply {
                    decision: TransferConflictDecision::Skip,
                    all: false,
                    wrong_job: true
                },
                false,
            ),
            ConflictAction::RejectedReply
        );
        assert_eq!(
            policy.resolve(conflict(true, Some(version(1))), &mut StaleReply, false),
            ConflictAction::RejectedReply
        );
        let mut cancel_all = Reply {
            decision: TransferConflictDecision::Cancel,
            all: true,
            wrong_job: false,
        };
        assert_eq!(
            policy.resolve(conflict(true, Some(version(1))), &mut cancel_all, false),
            ConflictAction::Cancel
        );
        let mut skip = Reply {
            decision: TransferConflictDecision::Skip,
            all: false,
            wrong_job: false,
        };
        assert_eq!(
            policy.resolve(conflict(true, Some(version(1))), &mut skip, false),
            ConflictAction::Skip
        );
    }
}
