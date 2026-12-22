//! The desktop opt-in is a host setting. Keep a user's local quiet hours
//! encrypted beside the vault, independent of cache eviction or account saves.
use super::super::*;
use chrono::Timelike;
use robotou_otp::ente;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::Path;

const PURPOSE: &str = "robotou/mail/quiet/v1";

#[derive(Serialize, Deserialize)]
struct Policy {
    purpose: String,
    vault: PathBuf,
    hours: String,
}

fn minute(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    if b.len() != 5 || b[2] != b':' || !b[..2].iter().chain(&b[3..]).all(u8::is_ascii_digit) {
        return None;
    }
    let h: u32 = s[..2].parse().ok()?;
    let m: u32 = s[3..].parse().ok()?;
    (h < 24 && m < 60).then_some(h * 60 + m)
}

fn quiet(hours: &str, now: u32) -> Option<bool> {
    if hours.is_empty() {
        return Some(false);
    }
    let (start, end) = hours.split_once('-')?;
    let (start, end) = (minute(start)?, minute(end)?);
    if start == end {
        return None;
    }
    Some(if start < end {
        (start..end).contains(&now)
    } else {
        now >= start || now < end
    })
}

fn access(vault: &Path, ring: &Keyring, generation: u64, update: Option<&str>) -> Option<String> {
    let mut file = vault.as_os_str().to_owned();
    file.push(".alerts");
    let file = PathBuf::from(file);
    let valid = || ring.is_generation_unlocked(generation);
    let (unlock, current) = ring.get();
    if generation != current {
        return None;
    }
    let key = unlock?.key;
    let previous = match std::fs::File::open(&file) {
        Ok(f) => {
            let mut sealed = String::new();
            f.take(16385).read_to_string(&mut sealed).ok()?;
            if sealed.len() > 16384 {
                return None;
            }
            let plain = ente::open_with_key(sealed.strip_prefix("RTO-ALERTS-1\n")?, &key).ok()?;
            let p: Policy = serde_json::from_str(&plain).ok()?;
            if p.vault != vault || p.purpose != PURPOSE {
                return None;
            }
            quiet(&p.hours, 0)?;
            p.hours
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return None,
    };
    let Some(hours) = update.filter(|s| *s != previous) else {
        return valid().then_some(previous);
    };
    quiet(hours, 0)?;
    let plain = Zeroizing::new(
        serde_json::to_vec(&Policy {
            purpose: PURPOSE.into(),
            vault: vault.into(),
            hours: hours.into(),
        })
        .ok()?,
    );
    let mut tmp = tempfile::NamedTempFile::new_in(file.parent()?).ok()?;
    write!(tmp, "RTO-ALERTS-1\n{}", key.seal(&plain)).ok()?;
    tmp.as_file().sync_all().ok()?;
    if !valid() {
        return None;
    }
    tmp.persist(file).ok()?;
    Some(hours.to_owned())
}

pub(super) fn active(vault: &Path, ring: &Keyring, generation: u64) -> Option<bool> {
    let hours = access(vault, ring, generation, None)?;
    let local = chrono::Local::now();
    quiet(&hours, local.hour() * 60 + local.minute())
}

impl MailPane {
    pub(in crate::tui) fn quiet_hours(&mut self) {
        if self.part != Part::Whole || !self.pane_actions_available() {
            return;
        }
        let Some(hours) = self
            .path
            .as_deref()
            .and_then(|p| access(p, &self.keyring, self.seen, None))
        else {
            self.warn(t!("Cannot read or save quiet hours."));
            return;
        };
        self.quiet = Some((Field::line(&hours), false));
    }

    pub(in crate::tui) fn quiet_key(&mut self, key: KeyEvent) {
        let Some((mut f, _)) = self.quiet.take() else {
            return;
        };
        match key.code {
            KeyCode::Esc => (),
            KeyCode::Char('L') => self.lock_on_purpose(),
            KeyCode::Enter => {
                let hours = f.text.trim();
                if quiet(hours, 0).is_none() {
                    self.quiet = Some((f, true));
                    return;
                }
                if self
                    .path
                    .as_deref()
                    .and_then(|p| access(p, &self.keyring, self.seen, Some(hours)))
                    .is_some()
                {
                    self.say(t!("Quiet hours saved."));
                } else {
                    self.warn(t!("Cannot read or save quiet hours."));
                }
            }
            _ => {
                f.key(&key);
                self.quiet = Some((f, false));
            }
        }
    }
}

pub(in crate::tui) fn render(f: &Field, invalid: bool, area: Rect, buf: &mut Buffer) {
    use ratatui::widgets::{Clear, Paragraph, Widget, Wrap};
    Clear.render(area, buf);
    let mut lines = vec![
        Line::styled(t!("Desktop quiet hours"), Style::default().fg(Color::Cyan)),
        Line::raw(t!(
            "Local time · HH:MM-HH:MM · Leave blank to disable quiet hours."
        )),
        Line::raw(t!("Example 22:00-07:00 · Enter Save · Esc Cancel · L Lock")),
    ];
    lines.extend(f.draw(true));
    if invalid {
        lines.push(Line::styled(
            t!("Enter two different times in 24-hour format."),
            Style::default().fg(Color::Red),
        ));
    }
    lines.push(Line::raw(t!(
        "Enable desktop mail notifications in Automatic sync. Alerts contain no message details."
    )));
    Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .render(area, buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_policy_or_stale_key_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let pane = super::super::super::tests::opened(dir.path());
        let vault = pane.path.as_deref().unwrap();
        let ring = &pane.keyring;
        let generation = pane.seen;
        assert_eq!(active(vault, ring, generation), Some(false));
        let now = chrono::Local::now();
        let minute = now.hour() * 60 + now.minute();
        let time = |m: u32| format!("{:02}:{:02}", m / 60 % 24, m % 60);
        let hours = format!("{}-{}", time(minute + 1440 - 60), time(minute + 60));
        access(vault, ring, generation, Some(&hours)).unwrap();
        assert_eq!(active(vault, ring, generation), Some(true));
        assert_eq!(active(vault, ring, generation + 1), None);
        std::fs::write(dir.path().join("mail/accounts.json.alerts"), "corrupt").unwrap();
        assert_eq!(active(vault, ring, generation), None);
        assert_eq!(access(vault, ring, generation, Some("")), None);
    }

    #[test]
    fn intervals_use_local_time_and_end_exclusively() {
        for (hours, now, expected) in [
            ("22:00-07:00", 1320, true),
            ("22:00-07:00", 419, true),
            ("22:00-07:00", 420, false),
            ("08:30-13:00", 510, true),
            ("08:30-13:00", 509, false),
            ("", 0, false),
        ] {
            assert_eq!(quiet(hours, now), Some(expected));
        }
        for s in [
            "22:00-22:00",
            "12:60-13:15",
            "24:00-09:00",
            "x",
            "外:00-09:00",
        ] {
            assert_eq!(quiet(s, 0), None);
        }
    }
}
