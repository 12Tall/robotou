//! The portable profile is an allowlist. Never walk data, keys or plugin executables.
use super::*;
use std::{fs, io::Write, path::Path};
use zip::{write::SimpleFileOptions, ZipWriter};

const FILES: &[&str] = &[
    "config.toml",
    "keymap.toml",
    robotou_sql::connections::FILE_NAME,
    "terminal-connections.json",
    "outlook-client-id",
    "quark-client-id",
];

fn archive(dir: &Path) -> Result<PathBuf> {
    let mut files: Vec<_> = FILES.iter().map(|name| name.to_string()).collect();
    let plugins = dir.join("plugins");
    if plugins.try_exists()? && fs::symlink_metadata(&plugins)?.is_dir() {
        for entry in fs::read_dir(plugins)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!(tr("Invalid plugin folder name.")))?;
            if name.contains(['/', '\\', ':'])
                || name.ends_with([' ', '.'])
                || name.chars().any(char::is_control)
            {
                bail!(t!("Invalid plugin folder name."));
            }
            files.push(format!("plugins/{name}/plugin.toml"));
        }
    }
    files.sort();
    let out = dir.join("exports");
    fs::create_dir_all(&out)?;
    if !fs::symlink_metadata(&out)?.is_dir() {
        bail!(t!("Invalid settings export folder."));
    }
    let mut temp = tempfile::NamedTempFile::new_in(&out)?;
    let mut archive = ZipWriter::new(temp.as_file_mut());
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o600);
    let mut total = 0;
    let mut empty = true;
    for name in files {
        let Some(bytes) = storage::read_bytes(&dir.join(&name))? else {
            continue;
        };
        empty = false;
        total += bytes.len();
        if total > 32 * 1024 * 1024 {
            bail!(t!("Settings archive exceeds 32 MiB."));
        }
        archive.start_file(format!("config/{name}"), options)?;
        archive.write_all(&bytes)?;
    }
    if empty {
        archive.add_directory("config/", options.unix_permissions(0o700))?;
    }
    archive.start_file("README.txt", options)?;
    writeln!(archive,"{}",tr("Close robotou on the new client. Copy the contents of config/ into its configuration directory, then restart."))?;
    writeln!(archive,"{}",tr("Review paths and inline values before sharing. Install plugins and reconnect credentials on the new client."))?;
    archive.finish()?.sync_all()?;
    let path = out.join(format!(
        "robotou-settings-{}.zip",
        chrono::Local::now().format("%Y%m%d-%H%M%S-%f")
    ));
    temp.persist_noclobber(&path)?;
    Ok(path)
}

impl SettingsPane {
    pub(super) fn export(&mut self, ctx: &mut Ctx) -> Result<()> {
        if self.dirty()
            || self.form.editing.is_some()
            || self.form.choosing()
            || self.pending.is_some()
            || self.wizard.is_some()
        {
            bail!(t!("Finish editing before exporting settings."));
        }
        let dir = self
            .dir
            .as_deref()
            .context(t!("configuration directory is unavailable"))?;
        let path = archive(dir)?;
        self.message = t!("Settings exported to {path}", path = home_short(&path));
        ctx.notify(self.message.clone());
        Ok(())
    }
}
