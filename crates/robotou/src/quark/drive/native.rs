use super::*;
use robotou_quark_addon::{Client, Failure};

impl From<Failure> for Error {
    fn from(value: Failure) -> Error {
        match value {
            Failure::Configuration => Error::Credentials,
            Failure::SignIn => Error::SignIn,
            Failure::Invalid => Error::Protocol,
            Failure::Cancelled => Error::Interrupted,
            Failure::Network => Error::Command,
            Failure::Local => Error::Local,
            Failure::Limit => Error::Limit,
        }
    }
}

pub(in crate::quark) fn connect() -> Result<Box<dyn Drive>> {
    match std::env::var("ROBOTOU_QUARK_CLIENT_ID") {
        Ok(id) => Ok(Box::new(Client::new(id)?)),
        Err(std::env::VarError::NotPresent) => Ok(Box::new(Cli::discover()?)),
        Err(_) => Err(Error::Credentials),
    }
}

impl Drive for Client {
    fn login(&mut self, cancel: &AtomicBool) -> Result<()> {
        Client::login(self, cancel, |url| {
            !matches!(
                crate::web_local::launch_app_window(url),
                crate::web_local::LaunchMode::Unavailable(_)
            )
        })?;
        Ok(())
    }
    fn browse(&self, parent: &str, stop: &AtomicBool, end: Instant) -> Result<Vec<Entry>> {
        if !valid_id(parent) {
            return Err(Error::Protocol);
        }
        let rows = self.list(parent, stop, end)?;
        let count = rows.len() as u64;
        entries_from_rows(rows.into_iter().map(Ok), parent, count)
    }
    fn change(
        &self,
        parent: &str,
        op: Change<'_>,
        stop: &AtomicBool,
        end: Instant,
    ) -> Result<String> {
        check(stop, end)?;
        if !valid_id(parent) {
            return Err(Error::Protocol);
        }
        let id = match op {
            Change::Folder(name) if normal_name(name) => self.folder(parent, name)?,
            Change::Move(id) if valid_id(id) && id != "0" && id != parent => {
                self.relocate(id, parent, stop, end)?;
                id.to_owned()
            }
            Change::Rename(old, name)
                if valid_id(&old.id)
                    && old.id != "0"
                    && old.id != parent
                    && normal_name(&old.name)
                    && normal_name(name) =>
            {
                self.rename(&old.id, &old.name, name)?;
                old.id.clone()
            }
            Change::Upload(file)
                if file.is_absolute()
                    && file.is_file()
                    && file
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(normal_name) =>
            {
                self.upload(parent, file, stop, end)?
            }
            _ => return Err(Error::Protocol),
        };
        if !valid_id(&id) || id == "0" || id == parent {
            return Err(Error::Protocol);
        }
        Ok(id)
    }
    fn download(&self, item: &Entry, dir: &Path, stop: &AtomicBool, end: Instant) -> Result<()> {
        check(stop, end)?;
        if !normal_name(&item.name) || item.dir || item.size > MAX_COPY {
            return Err(Error::Protocol);
        }
        let mut file = File::create_new(dir.join(&item.name)).map_err(|_| Error::Local)?;
        Client::download(self, &item.id, &item.name, item.size, &mut file, stop, end)?;
        Ok(())
    }
}
