//! Routes observed in the official Quark Drive Skill 1.0.20. The web and
//! API origins have distinct roles. Never send application keys to the web UI.
pub(super) const AUTHORIZE: &str = "https://pan.quark.cn/open/v1/oauth/authorize";
pub(super) const API: &str = "https://open-api-drive.quark.cn";
pub(super) const TOKEN: &str = "/open/v1/oauth/token";
pub(super) const LIST: &str = "/open/v1/file/list";
pub(super) const DOWNLOAD: &str = "/open/v1/file/get_download_url";
pub(super) const UPLOAD_PRE: &str = "/open/v1/file/upload_pre";
pub(super) const UPLOAD_URLS: &str = "/open/v1/file/get_upload_urls";
pub(super) const UPLOAD_FINISH: &str = "/open/v1/file/upload_finish";
pub(super) const MKDIR: &str = "/open/v1/dir";
pub(super) const MOVE: &str = "/open/v1/file/move";
pub(super) const TASK: &str = "/open/v1/task/query";
pub(super) const RENAME: &str = "/open/v1/file/rename/batch";

// Experimental. These require a registration provisioned for agent authorization.
pub(super) const QR_PAGE: &str = "/agent/v1/get_authorize_page_url";
pub(super) const QR_STATUS: &str = "/agent/v1/oauth/get_aac_by_pagecode";
pub(super) const QR_EXCHANGE: &str = "/agent/v1/oauth/agent_auth_code";
