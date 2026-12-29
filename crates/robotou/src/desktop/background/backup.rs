//! One background transfer at a time. Saved likes and file uploads form the queue.
use super::{
    cache,
    catalog::{Picture, RETIRED},
    likes::Likes,
    Background, Duration, Gallery, Instant, Receiver, TryRecvError,
};
use robotou_quark_addon::Client;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Backup {
    pub(super) active: Option<(String, Receiver<bool>)>,
    failed: HashMap<String, Instant>,
    next: Option<Instant>,
}

impl Backup {
    pub(super) fn retry(&mut self) {
        self.failed.clear();
        self.next = None;
    }

    pub(super) fn status(&self, pic: &Picture, likes: &Likes) -> Option<&'static str> {
        use robotou_core::i18n::tr;
        let id = pic.sha256;
        if !eligible(pic, likes) {
            return None;
        }
        Some(if likes.saved(id) {
            tr("Saved to Quark")
        } else if self.active.as_ref().is_some_and(|(key, _)| key == id) {
            tr("Saving to Quark…")
        } else if self.failed.contains_key(id) {
            tr("Quark retry · F5")
        } else {
            tr("Quark pending")
        })
    }
}

fn eligible(pic: &Picture, likes: &Likes) -> bool {
    let id = pic.sha256;
    !likes.hidden(id)
        && if pic.imported() {
            likes.uploaded_file(id)
        } else {
            likes.count(id) > 0
        }
}

fn picture(gallery: &Gallery, i: usize) -> Picture<'_> {
    if i < gallery.len() {
        gallery.picture(i)
    } else {
        RETIRED[i - gallery.len()]
    }
}

impl Background {
    pub(super) fn next_backup(&self, now: Instant) -> Option<usize> {
        // Finish explicitly uploaded files even when the wallpaper is hidden.
        let personal = self.gallery.len() - self.gallery.imported.len();
        (personal..self.gallery.len())
            .chain(std::iter::once(self.settings.index))
            .chain(0..self.gallery.len() + RETIRED.len())
            .find(|&i| {
                let pic = picture(&self.gallery, i);
                let id = pic.sha256;
                eligible(&pic, &self.likes)
                    && !self.likes.saved(id)
                    && self.backup.failed.get(id).is_none_or(|until| *until <= now)
            })
    }

    pub(super) fn poll_backup(&mut self, visible: bool) -> bool {
        let now = Instant::now();
        if let Some((id, rx)) = &self.backup.active {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Ok(true) => {
                    self.likes.mark_saved(id);
                    self.backup.failed.remove(id);
                    self.changed();
                }
                _ => {
                    self.backup
                        .failed
                        .insert(id.clone(), now + Duration::from_secs(300));
                }
            }
            self.backup.active = None;
            return true;
        }
        if self.clear_pending
            || self.work.is_some()
            || self.refreshing.is_some()
            || self.backup.next.is_some_and(|due| now < due)
        {
            return false;
        }
        self.backup.next = Some(now + Duration::from_secs(2));
        let Some(i) = self.next_backup(now) else {
            return false;
        };
        if (!visible || !self.settings.enabled) && !picture(&self.gallery, i).imported() {
            return false;
        }
        if !crate::addons::is_enabled("quark") {
            return false;
        }
        let Ok(client) = Client::local() else {
            return false;
        };
        if !client.session_available() {
            return false;
        }
        let gallery = self.gallery.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.backup.active = Some((picture(&gallery, i).sha256.to_owned(), rx));
        let _ = std::thread::Builder::new()
            .name("background-quark".into())
            .spawn(move || {
                let pic = picture(&gallery, i);
                let ok = cache::for_drive(&pic).is_some_and(|data| {
                    client.session_available()
                        && crate::quark::mount::save_background(&client, &data)
                });
                let _ = tx.send(ok);
            });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Settings, PICTURES};
    use super::*;

    #[test]
    fn importing_files_does_not_upload_old_private_likes() {
        let mut personal = PICTURES[0];
        personal.path = "local";
        let mut likes = Likes::default();
        likes.add(personal.sha256);
        assert!(!eligible(&personal, &likes));
        likes.queue_upload(personal.sha256);
        assert!(eligible(&personal, &likes));
        likes.hide(personal.sha256);
        assert!(!eligible(&personal, &likes));
    }

    #[test]
    fn retired_likes_are_copied_but_never_displayed() {
        let mut bg = Background::with_settings(Settings::default());
        assert_eq!(RETIRED.len(), 5);
        for pic in RETIRED {
            bg.likes.add(pic.sha256);
            let i = bg.next_backup(Instant::now()).unwrap();
            assert_eq!(picture(&bg.gallery, i).sha256, pic.sha256);
            assert!(bg.gallery.index_of(pic.sha256).is_none());
            assert!(!bg.available().contains(&i));
            bg.likes.mark_saved(pic.sha256);
        }
    }

    #[test]
    fn backfill_survives_restart_and_retries_without_losing_likes() {
        let mut bg = Background::with_settings(Settings::default());
        let a = PICTURES[0].sha256;
        let b = PICTURES[1].sha256;
        bg.likes.add(a);
        bg.likes.add(b);
        bg.likes.add(b);
        bg.likes.hide(b);
        assert_eq!(bg.next_backup(Instant::now()), Some(0));
        let finish = |bg: &mut Background, ok| {
            let (tx, rx) = std::sync::mpsc::channel();
            bg.backup.active = Some((a.to_string(), rx));
            tx.send(ok).unwrap();
            assert!(bg.poll_backup(false));
            bg.save_at = None;
        };
        finish(&mut bg, false);
        assert_eq!(bg.next_backup(Instant::now()), None);
        bg.backup.retry();
        assert_eq!(bg.next_backup(Instant::now()), Some(0));
        finish(&mut bg, true);
        bg.likes = toml::from_str(&toml::to_string(&bg.likes).unwrap()).unwrap();
        bg.likes.add(a);
        assert_eq!(bg.next_backup(Instant::now()), None);
        bg.likes.restore(b);
        assert_eq!(bg.next_backup(Instant::now()), Some(1));
        assert_eq!(bg.likes.count(a), 2);
        assert_eq!(bg.likes.count(b), 2);
    }
}
