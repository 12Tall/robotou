use super::*;
use robotou_quark_addon::{Client, Failure, QrApp};

impl From<Failure> for Error {
    fn from(value: Failure) -> Error {
        match value {
            Failure::Configuration => Error::Credentials,
            Failure::SignIn => Error::SignIn,
            Failure::Browser => Error::Browser,
            Failure::Denied => Error::Denied,
            Failure::Expired => Error::QrExpired,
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

fn profile() -> Result<(String, bool)> {
    let stored = match fs::read_to_string(profile_path()?) {
        Ok(id) => id.trim().to_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return Err(Error::Local),
    };
    let qr_id = stored.strip_prefix("qr:");
    match std::env::var("ROBOTOU_QUARK_CLIENT_ID") {
        Ok(id) if Client::valid_id(&id) => Ok((id.clone(), qr_id == Some(id.as_str()))),
        Err(std::env::VarError::NotPresent) => {
            let id = qr_id.unwrap_or(&stored);
            if id.is_empty() {
                return Err(Error::Missing);
            }
            if !Client::valid_id(id) {
                return Err(Error::Credentials);
            }
            Ok((id.to_owned(), qr_id.is_some()))
        }
        _ => Err(Error::InvalidEnv),
    }
}

pub(in crate::quark) fn configured_id() -> Result<String> {
    profile().map(|(id, _)| id)
}

pub(in crate::quark) fn uses_qr() -> bool {
    matches!(profile(), Ok((_, true)))
}

pub(in crate::quark) fn connect() -> Result<Box<dyn Drive>> {
    let (id, qr) = profile()?;
    if qr {
        Ok(Box::new(QrApp::connect(&id)?))
    } else {
        Ok(Box::new(Client::new(id)?))
    }
}

pub(in crate::quark) fn login_qr(
    app: Option<&QrApp>,
    stop: &AtomicBool,
    show: impl FnOnce(&str, Instant) -> bool,
    accept: impl FnOnce() -> bool,
) -> Result<Box<dyn Drive>> {
    use robotou_core::session::{atomic_write, AtomicWrite};
    let saved;
    let register = app.is_some();
    let app = if let Some(app) = app {
        app
    } else {
        let (id, qr) = profile()?;
        if !qr {
            return Err(Error::Missing);
        }
        saved = QrApp::load(&id)?;
        &saved
    };
    let client = app.authorize(stop, show, accept)?;
    if register && !stop.load(Ordering::Acquire) {
        atomic_write(
            &profile_path()?,
            format!("qr:{}", app.id()).as_bytes(),
            AtomicWrite::Replace,
        )
        .map_err(|_| Error::Local)?;
    }
    Ok(Box::new(client))
}

pub(in crate::quark) fn enroll(
    setup: super::super::setup::Setup,
    stop: &AtomicBool,
    open: &dyn Fn(&str) -> bool,
) -> Result<Box<dyn Drive>> {
    use robotou_core::session::{atomic_write, AtomicWrite};
    let id = setup.id;
    let client = Client::enroll(id.clone(), setup.signing, setup.secret, stop, open)?;
    if std::env::var_os("ROBOTOU_QUARK_CLIENT_ID").is_none() || uses_qr() {
        atomic_write(&profile_path()?, id.as_bytes(), AtomicWrite::Replace)
            .map_err(|_| Error::Local)?;
    }
    Ok(Box::new(client))
}

impl Drive for Client {
    fn login(&mut self, cancel: &AtomicBool, open: &dyn Fn(&str) -> bool) -> Result<()> {
        Client::login(self, cancel, open)?;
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
