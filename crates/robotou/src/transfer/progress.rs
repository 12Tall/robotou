use robotou_core::{TransferCounts, TransferFileOutcome};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Default)]
pub(crate) struct Cancellation {
    requested: Arc<AtomicBool>,
}

impl Cancellation {
    pub fn request(&self) {
        self.requested.store(true, Ordering::Release);
    }
    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.requested)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TransferProgress {
    pub counts: TransferCounts,
    pub completed_bytes: u64,
    pub directories_created: u64,
    pub directories_succeeded: u64,
    pub directories_skipped: u64,
    pub skipped_git: u64,
    pub skipped_links: u64,
    pub skipped_special: u64,
    pub errors: Vec<String>,
    pub scan_unknown_remainder: u64,
    pub stopping_after_current_file: bool,
}

impl TransferProgress {
    pub fn new(total_files: u64, total_bytes_known: bool) -> Self {
        Self {
            counts: TransferCounts {
                total: total_files,
                ..TransferCounts::default()
            },
            scan_unknown_remainder: u64::from(!total_bytes_known),
            ..Self::default()
        }
    }

    pub fn account(&mut self, outcome: TransferFileOutcome, bytes: u64) {
        match outcome {
            TransferFileOutcome::Copied => {
                self.counts.copied += 1;
                self.completed_bytes = self.completed_bytes.saturating_add(bytes);
            }
            TransferFileOutcome::Skipped => self.counts.skipped += 1,
            TransferFileOutcome::NotStarted => self.counts.not_started += 1,
            TransferFileOutcome::Failed => self.counts.failed += 1,
            TransferFileOutcome::OutcomeUnknown => self.counts.outcome_unknown += 1,
        }
    }

    pub fn finish_unstarted(&mut self) {
        let accounted = self.counts.copied
            + self.counts.skipped
            + self.counts.not_started
            + self.counts.failed
            + self.counts.outcome_unknown;
        self.counts.not_started += self.counts.total.saturating_sub(accounted);
    }

    pub fn successful(&self) -> bool {
        self.errors.is_empty()
            && !self.stopping_after_current_file
            && self.counts.skipped == 0
            && self.counts.not_started == 0
            && self.counts.failed == 0
            && self.counts.outcome_unknown == 0
            && self.directories_skipped == 0
            && (self.counts.total > 0
                || (self.directories_succeeded > 0
                    && self.skipped_git + self.skipped_links + self.skipped_special == 0))
    }

    pub fn summary(&self) -> String {
        let mut summary = robotou_core::t!(
            "{copied} copied, {skipped} skipped, {failed} failed, {not_started} not started",
            copied = self.counts.copied,
            skipped = self.counts.skipped,
            failed = self.counts.failed,
            not_started = self.counts.not_started
        );
        if self.directories_skipped > 0 {
            summary.push_str(&robotou_core::t!(
                ", {count} folder(s) skipped",
                count = self.directories_skipped
            ));
        }
        if self.counts.outcome_unknown > 0 {
            summary.push_str(&robotou_core::t!(
                ", {count} outcome unknown",
                count = self.counts.outcome_unknown
            ));
        }
        if self.skipped_git + self.skipped_links + self.skipped_special > 0 {
            summary.push_str(&robotou_core::t!(
                "; excluded: {git} .git, {links} link/junction, {special} special",
                git = self.skipped_git,
                links = self.skipped_links,
                special = self.skipped_special
            ));
        }
        if self.scan_unknown_remainder > 0 {
            summary.push_str(&robotou_core::t!(
                "; scan incomplete: {count} subtree(s) have an unknown remainder",
                count = self.scan_unknown_remainder
            ));
        }
        if !self.errors.is_empty() {
            summary.push_str(&robotou_core::t!("; errors: "));
            summary.push_str(&self.errors.join("; "));
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_counts_are_exact_and_summary_always_has_requested_counts() {
        let mut progress = TransferProgress::new(5, true);
        for outcome in [
            TransferFileOutcome::Copied,
            TransferFileOutcome::Skipped,
            TransferFileOutcome::Failed,
            TransferFileOutcome::OutcomeUnknown,
        ] {
            progress.account(outcome, 3);
        }
        progress.finish_unstarted();
        assert!(progress.counts.is_complete());
        assert_eq!(
            progress.summary(),
            "1 copied, 1 skipped, 1 failed, 1 not started, 1 outcome unknown"
        );
    }

    #[test]
    fn exclusions_are_reported_separately_from_regular_file_counts() {
        let mut progress = TransferProgress::new(1, true);
        progress.skipped_git = 1;
        progress.skipped_links = 2;
        progress.skipped_special = 3;
        progress.finish_unstarted();
        assert!(progress
            .summary()
            .contains("excluded: 1 .git, 2 link/junction, 3 special"));
        assert_eq!(progress.counts.skipped, 0);
    }

    #[test]
    fn directory_errors_are_visible_even_when_there_are_no_regular_files() {
        let mut progress = TransferProgress::new(0, true);
        progress.errors.push("could not create empty folder".into());
        assert!(progress.summary().contains("could not create empty folder"));
    }

    #[test]
    fn zero_files_need_a_successful_directory_root() {
        let mut empty_success = TransferProgress::new(0, true);
        empty_success.directories_succeeded = 1;
        assert!(empty_success.successful());

        let empty_failure = TransferProgress::new(0, true);
        assert!(!empty_failure.successful());

        let mut empty_skipped = TransferProgress::new(0, true);
        empty_skipped.directories_succeeded = 1;
        empty_skipped.directories_skipped = 1;
        assert!(!empty_skipped.successful());

        let mut excluded_only = TransferProgress::new(0, true);
        excluded_only.skipped_links = 1;
        assert!(!excluded_only.successful());
    }

    #[test]
    fn scan_uncertainty_is_stated_without_fabricating_file_totals() {
        let mut progress = TransferProgress::new(2, true);
        progress.scan_unknown_remainder = 3;
        progress.finish_unstarted();
        assert!(progress.summary().contains("unknown remainder"));
        assert_eq!(progress.counts.total, 2);
    }

    #[test]
    fn cancellation_is_a_boundary_flag_not_continuous_byte_progress() {
        let cancel = Cancellation::default();
        assert!(!cancel.requested());
        cancel.request();
        assert!(cancel.requested());
        let mut progress = TransferProgress::new(1, true);
        progress.account(TransferFileOutcome::Copied, 9);
        assert_eq!(
            progress.completed_bytes, 9,
            "bytes advance only after a file attempt"
        );
    }
}
