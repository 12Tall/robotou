use super::*;
use robotou_quark_addon::{Client, Failure};

impl From<Failure> for Error {
    fn from(value: Failure) -> Error {
        match value {
            Failure::Configuration => Error::Credentials,
            Failure::SignIn => Error::SignIn,
            Failure::Browser => Error::Browser,
            Failure::Invalid => Error::Protocol,
            Failure::Cancelled => Error::Interrupted,
            Failure::Network => Error::Command,
            Failure::Local => Error::Local,
            Failure::Limit => Error::Limit,
        }
    }
}

fn profile_path() -> Result<PathBuf> {
    Ok(robotou_core::config::config_dir()
        .ok_or(Error::Local)?
        .join("quark-client-id"))
}

pub(in crate::quark) fn configured_id() -> Result<String> {
    match std::env::var("ROBOTOU_QUARK_CLIENT_ID") {
        Ok(id) if Client::valid_id(&id) => Ok(id),
        Err(std::env::VarError::NotPresent) => match fs::read_to_string(profile_path()?) {
            Ok(id) => Ok(id.trim().to_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::Missing),
            Err(_) => Err(Error::Local),
        },
        Ok(_) | Err(_) => Err(Error::InvalidEnv),
    }
}

pub(in crate::quark) fn connect() -> Result<Box<dyn Drive>> {
    Ok(Box::new(Client::new(configured_id()?)?))
}

fn open_browser(url: &str) -> bool {
    !matches!(
        crate::web_local::launch_app_window(url),
        crate::web_local::LaunchMode::Unavailable(_)
    )
}

pub(in crate::quark) fn enroll(
    setup: super::super::setup::Setup,
    stop: &AtomicBool,
) -> Result<Box<dyn Drive>> {
    use robotou_core::session::{atomic_write, AtomicWrite};
    let id = setup.id;
    let client = Client::enroll(id.clone(), setup.signing, setup.secret, stop, open_browser)?;
    if std::env::var_os("ROBOTOU_QUARK_CLIENT_ID").is_none() {
        atomic_write(&profile_path()?, id.as_bytes(), AtomicWrite::Replace)
            .map_err(|_| Error::Local)?;
    }
    Ok(Box::new(client))
}

impl Drive for Client {
    fn login(&mut self, cancel: &AtomicBool) -> Result<()> {
        Client::login(self, cancel, open_browser)?;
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
