//! Quark Open API using a registered application's own credentials.
//! No cookies from browsers, bundled application keys or credentials in SSH requests.
mod oauth;
mod qr;
pub use qr::QrApp;
mod pages;
mod routes;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Configuration,
    SignIn,
    Browser,
    Denied,
    Expired,
    Network,
    Invalid,
    Cancelled,
    Local,
    Limit,
}
type Result<T> = std::result::Result<T, Failure>;
const SERVICE: &str = "robotou-quark";
pub const REDIRECT: &str = "http://127.0.0.1:43867/quark/callback";
const SCOPE: &str = "clouddrive.base clouddrive.netdisk";
const MAX_RESPONSE: u64 = 16 * 1024 * 1024;

pub struct Client {
    id: String,
    signing: Zeroizing<String>,
    token: Option<Zeroizing<String>>,
    http: ureq::Agent,
}

fn secret(id: &str, kind: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, &format!("{id}:{kind}")).map_err(|_| Failure::Configuration)
}
fn read_secret(id: &str, kind: &str) -> Result<Zeroizing<String>> {
    secret(id, kind)?
        .get_password()
        .ok()
        .filter(|s| !s.is_empty())
        .map(Zeroizing::new)
        .ok_or(Failure::Configuration)
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(Failure::Invalid)
}
fn check(stop: &AtomicBool, end: Instant) -> Result<()> {
    if stop.load(Ordering::Acquire) || Instant::now() >= end {
        Err(Failure::Cancelled)
    } else {
        Ok(())
    }
}
fn endpoint(raw: &str, upload: bool) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| Failure::Invalid)?;
    let host = url.domain().ok_or(Failure::Invalid)?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(host.ends_with(".quark.cn") || (upload && host.ends_with(".aliyuncs.com")))
    {
        return Err(Failure::Invalid);
    }
    Ok(url)
}
fn success(mut response: ureq::http::Response<ureq::Body>) -> Result<Value> {
    if !response.status().is_success() {
        return Err(Failure::Network);
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE)
        .read_to_vec()
        .map_err(|_| Failure::Network)?;
    let mut v: Value = serde_json::from_slice(&bytes).map_err(|_| Failure::Invalid)?;
    if v["status"] != 0 || (!v["errno"].is_null() && v["errno"] != 0) || !v["data"].is_object() {
        return Err(Failure::Invalid);
    }
    // Some versions return paging hints alongside data, others inside it.
    let mut data = v["data"].take();
    if data["metadata"].is_null() && v["metadata"].is_object() {
        data["metadata"] = v["metadata"].take();
    }
    Ok(data)
}
impl Client {
    pub fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }
    pub fn new(id: String) -> Result<Self> {
        if !Self::valid_id(&id) {
            return Err(Failure::Configuration);
        }
        let signing = read_secret(&id, "sign")?;
        let token = read_secret(&id, "access").ok();
        Ok(Self::with_keys(id, signing, token))
    }

    fn with_keys(id: String, signing: Zeroizing<String>, token: Option<Zeroizing<String>>) -> Self {
        let http = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        Self {
            id,
            signing,
            token,
            http,
        }
    }

    /// Persist a new application only after Quark accepts the authorization.
    pub fn enroll(
        id: String,
        signing: Zeroizing<String>,
        secret_value: Zeroizing<String>,
        stop: &AtomicBool,
        open: impl FnOnce(&str) -> bool,
    ) -> Result<Self> {
        if !Self::valid_id(&id) || signing.is_empty() || secret_value.is_empty() {
            return Err(Failure::Configuration);
        }
        let mut client = Self::with_keys(id, signing, None);
        client.authorize(stop, open, &secret_value, true)?;
        Ok(client)
    }

    pub fn login(&mut self, stop: &AtomicBool, open: impl FnOnce(&str) -> bool) -> Result<()> {
        let secret_value = read_secret(&self.id, "secret")?;
        self.authorize(stop, open, &secret_value, false)
    }
    fn authorize(
        &mut self,
        stop: &AtomicBool,
        open: impl FnOnce(&str) -> bool,
        secret_value: &str,
        enroll: bool,
    ) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(180);
        check(stop, end)?;
        let listener = TcpListener::bind("127.0.0.1:43867").map_err(|_| Failure::Local)?;
        let state = Uuid::new_v4().to_string();
        let authorize = oauth::authorize_url(&self.id, &state)?;
        if !open(authorize.as_str()) {
            return Err(Failure::Browser);
        }
        let code = oauth::wait_for_code(listener, &state, stop, end)?;
        check(stop, end)?;
        let access = self.exchange_code(&code, secret_value)?;
        check(stop, end)?;
        if enroll {
            for (kind, value) in [("sign", self.signing.as_str()), ("secret", secret_value)] {
                secret(&self.id, kind)?
                    .set_password(value)
                    .map_err(|_| Failure::Configuration)?;
            }
        }
        secret(&self.id, "access")?
            .set_password(&access)
            .map_err(|_| Failure::Configuration)?;
        self.token = Some(access);
        Ok(())
    }

    fn exchange_code(&self, code: &str, secret_value: &str) -> Result<Zeroizing<String>> {
        let data = self.request(
            routes::TOKEN,
            None,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", &self.id),
                ("client_secret", secret_value),
                ("scope", SCOPE),
                ("redirect_uri", REDIRECT),
            ],
        )?;
        Ok(Zeroizing::new(field(&data, "access_token")?.to_owned()))
    }

    fn request(&self, path: &str, body: Option<Value>, params: &[(&str, &str)]) -> Result<Value> {
        let mut url = Url::parse(routes::API).unwrap();
        url.set_path(path);
        url.query_pairs_mut()
            .append_pair("req_id", &Uuid::new_v4().to_string())
            .extend_pairs(params.iter().copied());
        if body.is_some() && path != routes::QR_PAGE {
            url.query_pairs_mut()
                .append_pair("access_token", self.token.as_ref().ok_or(Failure::SignIn)?);
        }
        let tm = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Failure::Local)?
            .as_millis()
            .to_string();
        let method = if body.is_some() { "POST" } else { "GET" };
        let hash = Sha256::new()
            .chain_update(format!("{method}&{path}&{tm}&"))
            .chain_update(self.signing.as_bytes())
            .finalize();
        let req = ureq::http::Request::builder()
            .method(method)
            .uri(url.as_str())
            .header("x-pan-client-id", &self.id)
            .header("x-pan-tm", tm)
            .header("x-pan-token", format!("{hash:x}"))
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(body.map(|v| v.to_string()).unwrap_or_default())
            .map_err(|_| Failure::Invalid)?;
        let response = self.http.run(req).map_err(|error| match error {
            ureq::Error::StatusCode(401 | 403) if path.starts_with("/agent/") => Failure::Denied,
            ureq::Error::StatusCode(401) if method == "POST" => Failure::SignIn,
            _ => Failure::Network,
        })?;
        success(response)
    }
    fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.request(path, Some(body), &[])
    }

    pub fn list(&self, parent: &str, stop: &AtomicBool, end: Instant) -> Result<Vec<Value>> {
        pages::list(self, parent, stop, end)
    }

    pub fn folder(&self, parent: &str, name: &str) -> Result<String> {
        let data = self.post(routes::MKDIR, json!({"pdir_fid":parent,"dir_path":name}))?;
        Ok(field(&data, "fid")?.to_owned())
    }
    pub fn relocate(&self, id: &str, target: &str, stop: &AtomicBool, end: Instant) -> Result<()> {
        let data = self.post(
            routes::MOVE,
            json!({"fid_list":[id],"to_pdir_fid":target,"action_type":1}),
        )?;
        if data["finish"] == 1 {
            return Ok(());
        }
        let task = field(&data, "task_id")?;
        loop {
            check(stop, end)?;
            std::thread::sleep(Duration::from_millis(300));
            let status = self.post(routes::TASK, json!({"task_id":task}))?;
            match status["status"].as_u64() {
                Some(2) => return Ok(()),
                Some(0 | 1) => (),
                _ => return Err(Failure::Invalid),
            }
        }
    }
    pub fn rename(&self, id: &str, old: &str, new: &str) -> Result<()> {
        // The host verifies the resulting ID and name by listing the destination.
        self.post(
            routes::RENAME,
            json!({"operation":"RENAME","batch_id":Uuid::new_v4().to_string(),
            "rename_list":[{"fid":id,"origin_file_name":old,"file_name":new}]}),
        )?;
        Ok(())
    }

    pub fn download(
        &self,
        id: &str,
        name: &str,
        size: u64,
        file: &mut File,
        stop: &AtomicBool,
        end: Instant,
    ) -> Result<()> {
        let data = self.post(routes::DOWNLOAD, json!({"fid":id}))?;
        if data["fid"] != id || data["file_name"] != name || data["size"] != size {
            return Err(Failure::Invalid);
        }
        let url = endpoint(field(&data, "download_url")?, false)?;
        let access = self.token.as_ref().ok_or(Failure::SignIn)?;
        if access.contains(';') {
            return Err(Failure::Invalid);
        }
        let mut response = self
            .http
            .get(url.as_str())
            .header(
                "Cookie",
                format!(
                    "x_pan_client_id={}; x_pan_access_token={}",
                    self.id,
                    access.as_str()
                ),
            )
            .call()
            .map_err(|_| Failure::Network)?;
        if !response.status().is_success() {
            return Err(Failure::Network);
        }
        let mut input = response.body_mut().as_reader().take(size + 1);
        let mut buf = [0; 65536];
        let mut bytes = 0;
        loop {
            check(stop, end)?;
            let n = input.read(&mut buf).map_err(|_| Failure::Network)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|_| Failure::Local)?;
            bytes += n as u64;
        }
        if bytes != size {
            return Err(Failure::Invalid);
        }
        Ok(())
    }
    pub fn upload(
        &self,
        parent: &str,
        path: &Path,
        stop: &AtomicBool,
        end: Instant,
    ) -> Result<String> {
        use std::io::Seek;
        let mut file = File::open(path).map_err(|_| Failure::Local)?;
        let size = file.metadata().map_err(|_| Failure::Local)?.len();
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or(Failure::Local)?;
        let mut sha = sha1::Sha1::new();
        let mut md = md5::Md5::new();
        let mut buf = [0; 65536];
        loop {
            check(stop, end)?;
            let n = file.read(&mut buf).map_err(|_| Failure::Local)?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
            md.update(&buf[..n]);
        }
        file.rewind().map_err(|_| Failure::Local)?;
        let data=self.post(routes::UPLOAD_PRE,json!({"file_name":name,"size":size,
            "pdir_fid":parent,"sha1":format!("{:x}",sha.finalize()),"md5":format!("{:x}",md.finalize()),
            "parallel_upload":false,"hash_update":false,"same_path_file_reuse":false}))?;
        if data["finish"] == 1 {
            return Ok(field(&data, "fid")?.into());
        }
        let task = field(&data, "task_id")?;
        let part = data["part_size"]
            .as_u64()
            .filter(|&n| n > 0 && n <= 64 * 1024 * 1024)
            .ok_or(Failure::Limit)?;
        let count = size.div_ceil(part).max(1);
        if count > 10_000 {
            return Err(Failure::Limit);
        }
        let mut done = Vec::new();
        for i in 0..count {
            check(stop, end)?;
            let len = part.min(size - i * part);
            let part_data = self.post(
                routes::UPLOAD_URLS,
                json!({"task_id":task,
                "part_info_list":[{"part_number":i+1,"part_size":len}]}),
            )?;
            let info = &part_data["upload_urls"][0];
            if info["part_number"] != i + 1 {
                return Err(Failure::Invalid);
            }
            let url = endpoint(field(info, "upload_url")?, true)?;
            let mut chunk = vec![0; len as usize];
            file.read_exact(&mut chunk).map_err(|_| Failure::Local)?;
            check(stop, end)?;
            let response = self
                .http
                .put(url.as_str())
                .header(
                    "Authorization",
                    field(&info["signature_info"], "signature")?,
                )
                .send(chunk.as_slice())
                .map_err(|_| Failure::Network)?;
            if !response.status().is_success() {
                return Err(Failure::Network);
            }
            let tag = response
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .ok_or(Failure::Invalid)?
                .trim_matches('"');
            if tag.is_empty() {
                return Err(Failure::Invalid);
            }
            done.push(json!({"part_number":i+1,"etag":tag}));
        }
        check(stop, end)?;
        let result = self.post(
            routes::UPLOAD_FINISH,
            json!({"task_id":task,"part_info_list":done}),
        )?;
        if result["finish"] != 1 {
            return Err(Failure::Invalid);
        }
        Ok(field(&result, "fid")?.into())
    }
}

#[cfg(test)]
mod tests;
