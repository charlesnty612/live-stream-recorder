//! Web 用户的固定三角色与权限点（#1717）。
//!
//! 角色只是权限点的集合；路由按权限点声明所需权限（见 [`required_permission`]），
//! 没有声明的路由只允许超管访问。「能不能」的判断统一在 [`super::policy`]，这里只是数据。

use axum::http::Method;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    Operator,
    Viewer,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Admin, Role::Operator, Role::Viewer];

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Operator => "operator",
            Role::Viewer => "viewer",
        }
    }

    pub fn permissions(self) -> &'static [Permission] {
        use Permission::*;
        match self {
            Role::Admin => Permission::ALL,
            Role::Operator => &[
                StreamerView,
                PreviewView,
                RecordingControl,
                StreamerEdit,
                UploadSubmit,
                TemplateEdit,
                ConfigView,
                LogView,
                FileView,
                ClipEdit,
            ],
            Role::Viewer => &[StreamerView, PreviewView, ConfigView, LogView, FileView],
        }
    }

    pub fn has(self, permission: Permission) -> bool {
        self.permissions().contains(&permission)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "admin" => Ok(Role::Admin),
            "operator" => Ok(Role::Operator),
            "viewer" => Ok(Role::Viewer),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Permission {
    #[serde(rename = "streamer.view")]
    StreamerView,
    #[serde(rename = "preview.view")]
    PreviewView,
    #[serde(rename = "recording.control")]
    RecordingControl,
    #[serde(rename = "streamer.edit")]
    StreamerEdit,
    /// 主播与全局配置里的 `*processor` 钩子、`override` 和主播的 ffmpeg 参数（`opt_args`）：
    /// 钩子走 `sh -c`，等于服务器 shell；ffmpeg 参数能让 ffmpeg 写任意文件
    #[serde(rename = "streamer.hooks")]
    StreamerHooks,
    #[serde(rename = "upload.submit")]
    UploadSubmit,
    #[serde(rename = "template.edit")]
    TemplateEdit,
    #[serde(rename = "account.manage")]
    AccountManage,
    /// 非超管看到的是脱敏版，见 `redact`
    #[serde(rename = "config.view")]
    ConfigView,
    #[serde(rename = "config.edit")]
    ConfigEdit,
    #[serde(rename = "log.view")]
    LogView,
    #[serde(rename = "file.view")]
    FileView,
    #[serde(rename = "user.manage")]
    UserManage,
    /// 切片工作台：打标记、保留场次、改切片草稿
    #[serde(rename = "clip.edit")]
    ClipEdit,
    /// Fleet 控制面：生成加入票据、移除节点
    #[serde(rename = "node.manage")]
    NodeManage,
}

impl Permission {
    pub const ALL: &'static [Permission] = &[
        Permission::StreamerView,
        Permission::PreviewView,
        Permission::RecordingControl,
        Permission::StreamerEdit,
        Permission::StreamerHooks,
        Permission::UploadSubmit,
        Permission::TemplateEdit,
        Permission::AccountManage,
        Permission::ConfigView,
        Permission::ConfigEdit,
        Permission::LogView,
        Permission::FileView,
        Permission::UserManage,
        Permission::ClipEdit,
        Permission::NodeManage,
    ];
}

/// 路由（axum 的路径模板）→ 所需权限点。
///
/// 返回 `None` 表示没有声明，只允许超管访问（默认拒绝）。新增路由必须在这里登记，
/// `every_registered_route_is_classified` 测试会扫描 `router.rs` / `app.rs` 保证这一点。
pub fn required_permission(method: &Method, route: &str, raw_path: &str) -> Option<Permission> {
    use Permission::*;
    let get = method == Method::GET || method == Method::HEAD;
    let permission = match route {
        "/v1/streamers" | "/v1/streamers/page" | "/v1/streamers/capabilities" | "/v1/overview"
            if get =>
        {
            StreamerView
        }
        "/v1/streamers" if method == Method::POST || method == Method::PUT => StreamerEdit,
        "/v1/streamers/{id}" if method == Method::DELETE => StreamerEdit,
        "/v1/streamers/{id}/pause" if method == Method::PUT => RecordingControl,
        "/v1/streamers/{id}/cover" | "/v1/streamers/{id}/avatar" if get => StreamerView,
        "/v1/streamers/{id}/live"
        | "/v1/streamers/{id}/live-url"
        | "/v1/streamers/{id}/danmaku"
        | "/v1/danmaku"
            if get =>
        {
            PreviewView
        }
        "/v1/streamers/{id}/live" if method == Method::DELETE || method == Method::POST => {
            PreviewView
        }
        "/v1/ws/live-rates" | "/v1/live-rates" if get => StreamerView,
        "/v1/sessions" | "/v1/sessions/{id}" | "/v1/sessions/{id}/keyframes" if get => FileView,
        "/v1/editor/projects"
        | "/v1/editor/projects/{id}"
        | "/v1/editor/projects/{id}/revisions/{revision}"
        | "/v1/editor/projects/{id}/revisions"
        | "/v1/editor/projects/{id}/history"
            if get =>
        {
            FileView
        }
        "/v1/editor/projects" if method == Method::POST => ClipEdit,
        "/v1/editor/projects/{id}/history" if method == Method::POST => ClipEdit,
        "/v1/editor/projects/{id}/agent/screen-take" if method == Method::POST => ClipEdit,
        "/v1/editor/projects/{id}/imports" if method == Method::POST => ClipEdit,
        "/v1/outputs"
        | "/v1/outputs/processing"
        | "/v1/editor/projects/{id}/exports"
        | "/v1/editor/projects/{id}/exports/{job}/download"
            if get =>
        {
            FileView
        }
        "/v1/editor/projects/{id}/exports/loudness" if method == Method::POST => FileView,
        "/v1/editor/projects/{id}/library/items/{item}" if method == Method::POST => ClipEdit,
        "/v1/editor/projects/{id}/exports"
        | "/v1/editor/projects/{id}/exports/{job}/cancel"
        | "/v1/editor/projects/{id}/exports/{job}/retry"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/editor/projects/{id}/media/{media}/{kind}" if get => FileView,
        "/v1/editor/projects/{id}/analysis" | "/v1/editor/projects/{id}/analysis/media/{media}"
            if get =>
        {
            FileView
        }
        "/v1/editor/setup" | "/v1/editor/transcription" if get => FileView,
        "/v1/editor/projects/{id}/resources/{kind}" if get => FileView,
        "/v1/editor/keys" if get => FileView,
        "/v1/editor/projects/{id}/graphics/{name}" if get => FileView,
        "/v1/editor/projects/{id}/graphic-media/{media}" if get => FileView,
        "/v1/editor/projects/{id}/render-assets" if get => FileView,
        "/v1/editor/projects/{id}/fonts" if get => FileView,
        "/v1/editor/projects/{id}/proxies" if get => FileView,
        "/v1/editor/projects/{id}/recent" | "/v1/editor/projects/{id}/recent/{media}/thumb"
            if get =>
        {
            FileView
        }
        "/v1/editor/projects/{id}/agent" if get => FileView,
        "/v1/editor/projects/{id}/shaders" if get => FileView,
        "/v1/editor/projects/{id}/agent/plan"
        | "/v1/editor/projects/{id}/agent/images/{image}"
        | "/v1/editor/projects/{id}/agent/files/{file}"
            if get =>
        {
            FileView
        }
        "/v1/editor/projects/{id}/agent/plan" if method == Method::PUT => ClipEdit,
        "/v1/editor/projects/{id}/agent"
        | "/v1/editor/projects/{id}/agent/cancel"
        | "/v1/editor/projects/{id}/agent/approve"
        | "/v1/editor/projects/{id}/agent/thread"
        | "/v1/editor/projects/{id}/agent/turns/{turn}/undo"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/editor/projects/{id}/recent/{media}/import" if method == Method::POST => ClipEdit,
        "/v1/editor/projects/{id}/proxies"
        | "/v1/editor/projects/{id}/proxies/{media}/cancel"
        | "/v1/editor/projects/{id}/proxies/{media}/retry"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/editor/projects/{id}/fonts" if method == Method::POST => ClipEdit,
        "/v1/editor/projects/{id}/graphics" if method == Method::POST => ClipEdit,
        "/v1/editor/model" if get => FileView,
        "/v1/editor/model" if method == Method::PUT => ConfigEdit,
        "/v1/editor/generators"
        | "/v1/editor/projects/{id}/generation"
        | "/v1/editor/projects/{id}/generation/{job}"
            if get =>
        {
            FileView
        }
        // 按 Router 实际方法拆开：`/generation` 只有 get+post，DELETE 只在 `/generation/{job}` 上。
        "/v1/editor/projects/{id}/generation" if method == Method::POST => ClipEdit,
        "/v1/editor/projects/{id}/generation/{job}"
            if method == Method::POST || method == Method::DELETE =>
        {
            ClipEdit
        }
        "/v1/editor/library/state" | "/v1/editor/library/preview/{source}/{sound}" if get => {
            FileView
        }
        "/v1/editor/library/search" if method == Method::POST => FileView,
        "/v1/editor/projects/{id}/library/online/{source}/{sound}" if method == Method::POST => {
            ClipEdit
        }
        "/v1/editor/keys/{provider}" if method == Method::PUT || method == Method::DELETE => {
            ConfigEdit
        }
        "/v1/editor/projects/{id}/library/folders"
        | "/v1/editor/projects/{id}/library/sounds/{sound}/{kind}"
            if get =>
        {
            FileView
        }
        "/v1/editor/projects/{id}/library/folders"
        | "/v1/editor/projects/{id}/library/folders/{folder}"
            if method == Method::PUT || method == Method::DELETE =>
        {
            ClipEdit
        }
        "/v1/editor/projects/{id}/brand"
        | "/v1/editor/projects/{id}/brand/files"
        | "/v1/editor/projects/{id}/brand/{scope}/{kit}/files/{name}"
            if get =>
        {
            FileView
        }
        "/v1/editor/projects/{id}/brand/{scope}/{kit}/files"
        | "/v1/editor/projects/{id}/brand/{scope}/{kit}/import"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/editor/projects/{id}/resources/{kind}"
            if method == Method::PUT || method == Method::DELETE =>
        {
            ClipEdit
        }
        "/v1/editor/transcription/download"
        | "/v1/editor/transcription/cancel"
        | "/v1/editor/transcription/select"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/editor/projects/{id}/analysis" | "/v1/editor/projects/{id}/analysis/{job}/cancel"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/editor/sessions/{id}/media/{media}/{kind}" if get => FileView,
        "/v1/editor/projects/{id}" if method == Method::PUT || method == Method::DELETE => ClipEdit,
        "/v1/sessions/{id}/media" if get => PreviewView,
        "/v1/sessions/{id}/markers" if get => FileView,
        "/v1/sessions/{id}/markers" if method == Method::POST => ClipEdit,
        "/v1/sessions/{id}/markers/{mid}"
            if method == Method::PATCH || method == Method::DELETE =>
        {
            ClipEdit
        }
        // 与 /v1/status 同级：三个角色都能看首页的系统状态
        "/v1/system-stats" if get => StreamerView,
        "/v1/sessions/{id}/clips" | "/v1/clips/{cid}" | "/v1/clips/{cid}/download" if get => {
            FileView
        }
        "/v1/sessions/{id}/clips" | "/v1/clips/{cid}/export" if method == Method::POST => ClipEdit,
        "/v1/sessions/{id}/clips/{cid}" if method == Method::PATCH || method == Method::DELETE => {
            ClipEdit
        }
        "/v1/clips/{cid}/cover" | "/v1/sessions/{id}/thumb" | "/v1/publish-jobs" if get => FileView,
        "/v1/clips/{cid}/cover" if method == Method::PUT || method == Method::DELETE => ClipEdit,
        "/v1/sessions/{id}/render-recipe"
        | "/v1/sessions/{id}/render-settings"
        | "/v1/sessions/{id}/render-assets"
        | "/v1/sessions/{id}/renders"
        | "/v1/renders"
        | "/v1/render-gpus"
        | "/v1/render-assets/{aid}"
        | "/v1/renders/{jid}"
        | "/v1/renders/{jid}/download"
        | "/v1/render-fonts/{id}"
            if get =>
        {
            FileView
        }
        "/v1/sessions/{id}/render-recipe" | "/v1/sessions/{id}/render-settings"
            if method == Method::PUT =>
        {
            ClipEdit
        }
        "/v1/sessions/{id}/render-assets"
        | "/v1/sessions/{id}/renders"
        | "/v1/renders/{jid}/cancel"
        | "/v1/renders/{jid}/retry"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/render-assets/{aid}" if method == Method::DELETE => ClipEdit,
        "/v1/renders/{jid}" if method == Method::DELETE => ClipEdit,
        // Preview converts a recipe snapshot but does not persist a change.
        "/v1/sessions/{id}/render-preview" if method == Method::POST => FileView,
        "/v1/render-tools" | "/v1/render-capabilities" if get => StreamerView,
        "/v1/outputs/{kind}/{id}/publish/covers"
            if method == Method::POST || method == Method::PUT =>
        {
            UploadSubmit
        }
        "/v1/outputs/{kind}/{id}/publish/covers/{cover}" if get => UploadSubmit,
        "/v1/clips/{cid}/publish"
        | "/v1/outputs/{kind}/{id}/publish/preview"
        | "/v1/outputs/{kind}/{id}/publish"
        | "/v1/publish-jobs"
        | "/v1/publish-jobs/preview"
        | "/v1/publish-jobs/resume"
        | "/v1/publish-jobs/{jid}/retry"
            if method == Method::POST =>
        {
            UploadSubmit
        }
        "/v1/publish-jobs/{jid}" if method == Method::DELETE => UploadSubmit,
        "/v1/healthz" if get => StreamerView,
        "/v1/configuration" if get => ConfigView,
        "/v1/configuration" if method == Method::PUT => ConfigEdit,
        // 转播会往外部平台推流、带上推流密钥，和 Fleet 节点管理一样只给超管
        "/v1/relay" | "/v1/relay/{id}" => NodeManage,
        "/v1/relay/{id}/log" if get => NodeManage,
        "/v1/relay/{id}/restart" if method == Method::POST => NodeManage,
        "/v1/douyu/validate-cookie" if method == Method::POST => ConfigEdit,
        "/v1/douyu/auth/status" if get => ConfigEdit,
        "/v1/streamers/{id}/mosaic-frame" if get => StreamerHooks,
        "/v1/douyu/auth/refresh" if method == Method::POST => ConfigEdit,
        // 连通性测试会用已保存的 key 调外部接口，归配置编辑；状态不含 key 和地址
        "/v1/auto-clip/test" if method == Method::POST => ConfigEdit,
        "/v1/auto-clip/status" | "/v1/auto-clip/jobs" if get => FileView,
        // 生成候选会花转写/模型的钱，和做切片一样归切片编辑
        "/v1/sessions/{id}/auto-clip" if get => FileView,
        "/v1/sessions/{id}/auto-clip" if method == Method::POST || method == Method::DELETE => {
            ClipEdit
        }
        // 候选：看和切片列表一样；接受会建切片草稿，丢弃也改候选，归切片编辑
        "/v1/sessions/{id}/suggestions" if get => FileView,
        "/v1/sessions/{id}/danmaku-density" if get => FileView,
        "/v1/sessions/{id}/suggestions/{sid}/accept"
        | "/v1/sessions/{id}/suggestions/{sid}/dismiss"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/streamer-info" | "/v1/streamer-info/files/{id}" if get => StreamerView,
        "/v1/sessions/{id}" if method == Method::PATCH || method == Method::DELETE => ClipEdit,
        "/v1/upload/streamers" | "/v1/upload/streamers/{id}" if get => StreamerView,
        "/v1/upload/streamers" if method == Method::POST => TemplateEdit,
        "/v1/upload/streamers/{id}" if method == Method::DELETE => TemplateEdit,
        // 编辑投稿模板时要从已登记的 B 站账号里选一个，所以列表与资料归模板编辑；
        // 新增、删除账号与扫码登录归账号管理。
        "/v1/users" | "/v1/users/{id}" if get => TemplateEdit,
        "/v1/users" if method == Method::POST => AccountManage,
        "/v1/users/{id}" if method == Method::DELETE => AccountManage,
        "/v1/users/{id}/archives" if get => AccountManage,
        "/v1/get_qrcode" if get => AccountManage,
        "/v1/login_by_qrcode" if method == Method::POST => AccountManage,
        "/bili/archive/pre" if get => UploadSubmit,
        "/v1/uploads" if method == Method::POST => UploadSubmit,
        "/v1/videos"
        | "/v1/activity-events"
        | "/v1/files/location"
        | "/v1/upload-queue"
        | "/v1/upload-queue/{id}"
            if get =>
        {
            FileView
        }
        // BUG-27：reveal 会回显真实路径、短视频解析/下载会发起外部请求并落盘，
        // 均为「会触发副作用的写操作」，Viewer 只读角色不得调用，提升到 RecordingControl。
        "/v1/files/reveal" if method == Method::POST => RecordingControl,
        "/v1/shortvideo/parse"
        | "/v1/shortvideo/download"
        | "/v1/shortvideo/batch"
        | "/v1/shortvideo/enumerate"
            if method == Method::POST =>
        {
            RecordingControl
        }
        "/v1/shortvideo/tasks" | "/v1/shortvideo/tasks/{id}" | "/v1/shortvideo/history" if get => {
            FileView
        }
        "/v1/shortvideo/tasks/{id}/cancel" | "/v1/shortvideo/tasks/{id}/retry"
            if method == Method::POST =>
        {
            RecordingControl
        }
        "/v1/shortvideo/cookie" if get => AccountManage,
        "/v1/shortvideo/cookie" if method == Method::POST || method == Method::DELETE => {
            AccountManage
        }
        // 持久化健康状态，与 /v1/status 同级（登录即可）
        "/v1/shortvideo/storage-status" if get => StreamerView,
        // 视频号捕获：列表与状态按主播列表同级；证书安装动系统信任链，只给超管；
        // 抓包启停按录制控制；把捕获流转成主播按新增主播同级。
        "/v1/wechat-capture/status" | "/v1/wechat-capture/streams" if get => StreamerView,
        "/v1/wechat-capture/cert/install" | "/v1/wechat-capture/cert/uninstall"
            if method == Method::POST =>
        {
            ConfigEdit
        }
        "/v1/wechat-capture/start" | "/v1/wechat-capture/stop" if method == Method::POST => {
            RecordingControl
        }
        "/v1/wechat-capture/record" if method == Method::POST => StreamerEdit,
        "/v1/session-merge-candidates" if get => ClipEdit,
        "/v1/session-groups"
        | "/v1/session-merge-candidates/{id}/confirm"
        | "/v1/session-merge-candidates/{id}/dismiss"
            if method == Method::POST =>
        {
            ClipEdit
        }
        "/v1/status" if get => StreamerView,
        // 三个角色都有 StreamerView，等于登录即可
        "/v1/tools" if get => StreamerView,
        "/v1/ws/logs" if get => LogView,
        // 桌面令牌换一次性传输票据（N2）：它自己校验桌面令牌，业务权限层只要求登录即可，
        // 否则无权限角色在桌面模式下连自己的 WebSocket / SSE 都建不起来。
        "/v1/desktop-ticket" if method == Method::POST => StreamerView,
        "/static/{path}" if get => {
            // 处理函数按百分号解码后的文件名取文件，这里也要按解码后的判断：
            // 否则 `/static/ds%5Fupdate.log` 读到的是日志，却只按录像的 file.view 放行
            let name = raw_path.rsplit('/').next().unwrap_or_default();
            let name = urlencoding::decode(name).unwrap_or_default();
            if crate::server::router::ALLOWED_LOG_FILES.contains(&&*name) {
                LogView
            } else {
                FileView
            }
        }
        // Fleet 控制面：节点、房间、模板、账号、告警与汇总的查看与 /v1/status 同级，管理、分派与清除告警归 node.manage
        "/v1/fleet/nodes"
        | "/v1/fleet/rooms"
        | "/v1/fleet/templates"
        | "/v1/fleet/accounts"
        | "/v1/fleet/alerts"
        | "/v1/fleet/summary"
        | "/v1/fleet/ha"
        | "/v1/node/ha"
        | "/v1/fleet/ha/candidates"
        | "/v1/node/ha/candidates"
            if get =>
        {
            StreamerView
        }
        // 一主一备：指定、解除、换上传主机、改参数、把本地行加入配对与交还的手动动作归 node.manage，场次的人工处理（备机直接投 / 放弃）与投稿同级
        "/v1/fleet/ha" if method == Method::PUT || method == Method::DELETE => NodeManage,
        "/v1/node/ha" if method == Method::PUT => NodeManage,
        "/v1/fleet/ha/role"
        | "/v1/node/ha/role"
        | "/v1/fleet/ha/join"
        | "/v1/node/ha/join"
        | "/v1/fleet/ha/handback/{kind}/{id}/{action}"
            if method == Method::POST =>
        {
            NodeManage
        }
        "/v1/fleet/ha/sessions/{key}/{action}" | "/v1/node/ha/sessions/{key}/{action}"
            if method == Method::POST =>
        {
            UploadSubmit
        }
        // Fleet 配置只含白名单字段，查看与空间配置同级；修改会下发到节点，归 node.manage
        "/v1/fleet/configuration"
        | "/v1/fleet/configuration/history"
        | "/v1/fleet/nodes/{id}/config"
            if get =>
        {
            ConfigView
        }
        "/v1/fleet/configuration" | "/v1/fleet/nodes/{id}/config" => NodeManage,
        "/v1/fleet/nodes/{id}"
        | "/v1/fleet/local-node"
        | "/v1/fleet/nodes/{id}/labels"
        | "/v1/fleet/alerts"
        | "/v1/fleet/alerts/{id}"
        | "/v1/fleet/join-tokens"
        | "/v1/fleet/join-tokens/{id}"
        | "/v1/fleet/rooms"
        | "/v1/fleet/rooms/{id}"
        | "/v1/fleet/rooms/{id}/assign"
        | "/v1/fleet/rooms/{id}/force"
        | "/v1/fleet/rooms/{id}/pause"
        | "/v1/fleet/templates"
        | "/v1/fleet/templates/{id}" => NodeManage,
        // 被控制面移除过的机器：恢复暂停中的原受管主播，与暂停 / 恢复单个主播同级
        "/v1/node/revoked/resume" if method == Method::POST => RecordingControl,
        "/v1/node/revoked" if method == Method::DELETE => RecordingControl,
        "/v1/web-users"
        | "/v1/web-users/roles"
        | "/v1/web-users/{id}"
        | "/v1/web-users/{id}/logout-all" => UserManage,
        _ => return None,
    };
    Some(permission)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    /// 递归收集 server 源码；测试文件本身不参与（它们只在测试里注册路由）。
    fn collect_sources(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_sources(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "tests.rs" || name.ends_with("_tests.rs") {
                    continue;
                }
                // 独立的假 OpenAI 服务，不属于应用 Router。
                if path
                    .to_string_lossy()
                    .replace('\\', "/")
                    .ends_with("auto_clip/fake.rs")
                {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&path) {
                    out.push((path, text));
                }
            }
        }
    }

    /// 源码里所有 `.route("...", ...)` 的路径字面量（不解析方法，只判路径是否存在）。
    fn registered_route_paths(sources: &[(PathBuf, String)]) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        for (_, source) in sources {
            let source = strip_test_items(source);
            let mut rest = source.as_str();
            while let Some(index) = rest.find(".route(") {
                let open = index + ".route".len();
                let Some(close) = matching_paren(rest, open) else {
                    break;
                };
                let call = &rest[open + 1..close];
                rest = &rest[close + 1..];
                let Some(path_start) = call.find('"') else {
                    continue;
                };
                let after_path = &call[path_start + 1..];
                let Some(path_end) = after_path.find('"') else {
                    continue;
                };
                paths.insert(after_path[..path_end].to_string());
            }
        }
        paths
    }

    /// 权限表里声明过的路径（`required_permission` 的 match 分支里的字符串字面量）。
    ///
    /// 用它做「路径是否存在」的反向校验：路径在 Router 上完全没有 ⇒ 空权限项，必须删。
    fn permission_table_paths() -> Vec<String> {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server/infrastructure/permissions.rs");
        let Ok(source) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        let start = source
            .find("pub fn required_permission")
            .expect("权限函数不见了");
        let rest = &source[start..];
        let end = rest
            .find("_ => return None")
            .map(|i| i + start)
            .unwrap_or(source.len());
        let body = &source[start..end];
        let mut paths = BTreeSet::new();
        let bytes = body.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] != b'"' {
                index += 1;
                continue;
            }
            let from = index + 1;
            let mut to = from;
            while to < bytes.len() && bytes[to] != b'"' {
                to += if bytes[to] == b'\\' { 2 } else { 1 };
            }
            if to <= bytes.len() {
                let literal = &body[from..to.min(bytes.len())];
                if literal.starts_with('/') {
                    paths.insert(literal.to_string());
                }
            }
            index = to + 1;
        }
        paths.into_iter().collect()
    }

    /// 去掉 `#[cfg(test)]` 的模块/条目，避免把测试里注册的路由算进来。
    fn strip_test_items(source: &str) -> String {
        let mut out = source.to_string();
        while let Some(index) = out.find("#[cfg(test)]") {
            let after_attr = index + "#[cfg(test)]".len();
            let rest = out[after_attr..].trim_start();
            let skipped = out.len() - after_attr - rest.len();
            let item_start = after_attr + skipped;
            if rest.starts_with("mod") {
                let after_mod = item_start + "mod".len();
                let tail = &out[after_mod..];
                let semi = tail.find(';');
                let brace = tail.find('{');
                match (semi, brace) {
                    (Some(semi), Some(brace)) if semi < brace => {
                        out.replace_range(index..after_mod + semi + 1, "");
                        continue;
                    }
                    (_, Some(brace)) => {
                        if let Some(end) = matching_brace(&out[after_mod..], brace) {
                            out.replace_range(index..after_mod + end + 1, "");
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            out.replace_range(index..after_attr, "");
        }
        out
    }

    /// 找到花括号配对的位置（跳过字符串与注释里的花括号）。
    /// `#[cfg(test)] mod tests { ... }` 必须用花括号配对；用 matching_paren 会把
    /// 模块内第一个函数调用的右圆括号当成结尾，导致测试模块没被剥掉、误报测试用 mock 路由。
    fn matching_brace(text: &str, open: usize) -> Option<usize> {
        let bytes = text.as_bytes();
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        let mut in_line_comment = false;
        let mut in_block_comment = false;
        let mut index = open;
        while index < bytes.len() {
            let byte = bytes[index];
            if in_line_comment {
                if byte == b'\n' {
                    in_line_comment = false;
                }
                index += 1;
                continue;
            }
            if in_block_comment {
                if byte == b'*' && index + 1 < bytes.len() && bytes[index + 1] == b'/' {
                    in_block_comment = false;
                    index += 2;
                    continue;
                }
                index += 1;
                continue;
            }
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                index += 1;
                continue;
            }
            if byte == b'/' && index + 1 < bytes.len() {
                if bytes[index + 1] == b'/' {
                    in_line_comment = true;
                    index += 2;
                    continue;
                }
                if bytes[index + 1] == b'*' {
                    in_block_comment = true;
                    index += 2;
                    continue;
                }
            }
            match byte {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(index);
                    }
                }
                _ => {}
            }
            index += 1;
        }
        None
    }

    /// 找到括号配对的位置（跳过字符串里的括号）。
    fn matching_paren(text: &str, open: usize) -> Option<usize> {
        let bytes = text.as_bytes();
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        for (index, byte) in bytes.iter().enumerate().skip(open) {
            if in_string {
                if escaped {
                    escaped = false;
                } else if *byte == b'\\' {
                    escaped = true;
                } else if *byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match *byte {
                b'"' => in_string = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(index);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// 从 get/post 链式写法里取出每个注册过的方法。
    fn route_methods(text: &str) -> Vec<Method> {
        let bytes = text.as_bytes();
        let mut methods = Vec::new();
        let mut in_string = false;
        let mut escaped = false;
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                index += 1;
                continue;
            }
            if byte == b'"' {
                in_string = true;
                index += 1;
                continue;
            }
            if byte.is_ascii_alphabetic() {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                let word = &text[start..index];
                let mut after = index;
                while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                    after += 1;
                }
                if after < bytes.len() && bytes[after] == b'(' {
                    let method = match word {
                        "get" | "head" => Some(Method::GET),
                        "post" => Some(Method::POST),
                        "put" => Some(Method::PUT),
                        "patch" => Some(Method::PATCH),
                        "delete" => Some(Method::DELETE),
                        _ => None,
                    };
                    if let Some(method) = method
                        && !methods.contains(&method)
                    {
                        methods.push(method);
                    }
                }
                continue;
            }
            index += 1;
        }
        methods
    }

    /// 收集返回 `MethodRouter` 的工厂函数（如 `cover_route`），记录它们注册的方法。
    fn method_router_factories(sources: &[(PathBuf, String)]) -> BTreeMap<String, Vec<Method>> {
        let mut factories = BTreeMap::new();
        for (_, source) in sources {
            let source = strip_test_items(source);
            let mut rest = source.as_str();
            while let Some(index) = rest.find("fn ") {
                rest = &rest[index + 3..];
                let name_len = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(0);
                let name = &rest[..name_len];
                let Some(open) = rest.find('(') else { break };
                let Some(close) = matching_paren(rest, open) else {
                    break;
                };
                let signature = &rest[..close];
                let body = &rest[close..];
                let body_end = body.find('{').unwrap_or(0);
                let ret = &signature[body_end.min(signature.len())..];
                if ret.contains("MethodRouter") {
                    if let Some(brace) = body.find('{') {
                        if let Some(end) = matching_brace(body, brace) {
                            let methods = route_methods(&body[brace..=end]);
                            if !methods.is_empty() {
                                factories.insert(name.to_string(), methods);
                            }
                        }
                    }
                }
                rest = body;
            }
        }
        factories
    }

    /// 以真实 Router 源码为事实源，提取 (方法, 路径模板)；helper 与工厂路由都要覆盖。
    fn registered_routes(sources: &[(PathBuf, String)]) -> Vec<(Method, String)> {
        let factories = method_router_factories(sources);
        let mut routes = Vec::new();
        for (_, source) in sources {
            let source = strip_test_items(source);
            let mut rest = source.as_str();
            while let Some(index) = rest.find(".route(") {
                let open = index + ".route".len();
                let Some(close) = matching_paren(rest, open) else {
                    break;
                };
                let call = &rest[open + 1..close];
                rest = &rest[close + 1..];
                let Some(path_start) = call.find('"') else {
                    continue;
                };
                let after_path = &call[path_start + 1..];
                let Some(path_end) = after_path.find('"') else {
                    continue;
                };
                let path = &after_path[..path_end];
                let handler = &after_path[path_end + 1..];
                let mut methods = route_methods(handler);
                if methods.is_empty() {
                    // 形如 `.route(path, cover_route())`：跟随工厂函数。
                    let factory = handler
                        .trim_start_matches(|c: char| c == ',' || c.is_whitespace() || c == '&');
                    let name_len = factory
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(0);
                    if let Some(resolved) = factories.get(&factory[..name_len]) {
                        methods = resolved.clone();
                    }
                }
                for method in methods {
                    routes.push((method, path.to_string()));
                }
            }
        }
        routes
    }

    /// storage-status 移入受保护路由后必须登记权限点。
    #[test]
    fn storage_status_is_classified() {
        use axum::http::Method;
        assert_eq!(
            required_permission(
                &Method::GET,
                "/v1/shortvideo/storage-status",
                "/v1/shortvideo/storage-status"
            ),
            Some(Permission::StreamerView)
        );
    }
    /// 逐方法逐模板校验：新路由未登记、登记的方法与 Router 不一致都会失败。
    #[test]
    fn every_registered_route_is_classified() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server");
        let mut sources = Vec::new();
        collect_sources(&root, &mut sources);
        assert!(sources.len() > 50, "只扫到 {} 个源码文件", sources.len());

        // 有意不挂权限层：登录/注册对外公开，/v1/me* 只要求登录，
        // 会员接口靠会员门禁，桌面票据靠桌面令牌，短链桥接在权限层之外。
        let unguarded = [
            "/v1/users/login",
            "/v1/users/register",
            "/v1/users/biliup",
            "/v1/logout",
            "/v1/me",
            "/v1/me/password",
            "/v1/desktop-ticket",
            // shortvideo 桥接路由：由 bridge_router() 在权限层之外合并，靠一次性
            // bridge token 鉴权，不属于 Web 权限点的管辖范围。
            "/v1/shortvideo/bridge/callback",
            "/v1/shortvideo/storage-status",
        ];
        let routes = registered_routes(&sources);
        let mut pairs = BTreeSet::new();
        for (method, route) in routes {
            pairs.insert((method.clone(), route.clone()));
            if unguarded.contains(&route.as_str()) {
                continue;
            }
            assert!(
                required_permission(&method, &route, &route).is_some(),
                "路由 {method} {route} 没有按方法登记权限点，非超管会被一律拒绝"
            );
        }
        assert!(pairs.len() >= 200, "只扫到 {} 条 (方法, 路由)", pairs.len());

        // 反向：权限表里登记过、但 Router 上不存在的方法/路径是死条目，必须失败。
        let paths: BTreeSet<String> = pairs.iter().map(|(_, path)| path.clone()).collect();
        // 死条目 = 权限表里登记的「路径」在 Router 上完全不存在（如已删除的 /links）。
        //
        // 不按 (方法, 路径) 判定：权限表刻意用 `if method==POST||PUT||PATCH` 这类写法
        // 把同一路径的未来方法一并 fail-closed，这些方法当前没有路由是**有意为之**的
        // 防御声明，删掉反而是降低防护。方案 要清理的是「空权限项」。
        let permission_paths = permission_table_paths();
        let router_paths = registered_route_paths(&sources);
        let mut dead = Vec::new();
        for path in &permission_paths {
            if unguarded.contains(&path.as_str()) {
                continue;
            }
            // 用「所有 .route 字面量路径」判断存在性：工厂路由（cover_route 等）
            // 的方法可能解析不出，但路径本身一定在源码里。
            if !router_paths.contains(path) && !paths.contains(path) {
                dead.push(path.clone());
            }
        }
        // 一次列全：逐个 panic 要反复重建才能看齐，且容易只修第一条。
        assert!(
            dead.is_empty(),
            "权限表存在 {} 条死条目（Router 上并不存在）：\n{}",
            dead.len(),
            dead.join("\n")
        );
    }

    #[test]
    fn unregistered_routes_default_deny() {
        for method in [
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ] {
            assert_eq!(
                required_permission(&method, "/v1/never-registered", "/v1/never-registered"),
                None,
                "未登记路由必须默认拒绝"
            );
        }
    }

    #[test]
    fn roles_follow_the_approved_matrix() {
        use Permission::*;
        for permission in Permission::ALL {
            assert!(Role::Admin.has(*permission));
        }
        for permission in [
            StreamerHooks,
            AccountManage,
            ConfigEdit,
            UserManage,
            NodeManage,
        ] {
            assert!(!Role::Operator.has(permission), "{permission:?}");
            assert!(!Role::Viewer.has(permission), "{permission:?}");
        }
        for permission in [
            RecordingControl,
            StreamerEdit,
            UploadSubmit,
            TemplateEdit,
            ClipEdit,
        ] {
            assert!(Role::Operator.has(permission), "{permission:?}");
            assert!(!Role::Viewer.has(permission), "{permission:?}");
        }
        for permission in [StreamerView, PreviewView, ConfigView, LogView, FileView] {
            assert!(Role::Operator.has(permission), "{permission:?}");
            assert!(Role::Viewer.has(permission), "{permission:?}");
        }
    }

    #[test]
    fn validating_douyu_credentials_requires_configuration_editing() {
        assert_eq!(
            required_permission(
                &Method::POST,
                "/v1/douyu/validate-cookie",
                "/v1/douyu/validate-cookie",
            ),
            Some(Permission::ConfigEdit)
        );
        for role in Role::ALL {
            assert_eq!(role.has(Permission::ConfigEdit), role == Role::Admin);
        }
        assert_eq!(
            required_permission(
                &Method::GET,
                "/v1/douyu/validate-cookie",
                "/v1/douyu/validate-cookie",
            ),
            None
        );
    }

    #[test]
    fn static_route_distinguishes_logs_from_recordings() {
        assert_eq!(
            required_permission(&Method::GET, "/static/{path}", "/static/ds_update.log"),
            Some(Permission::LogView)
        );
        assert_eq!(
            required_permission(&Method::GET, "/static/{path}", "/static/a.flv"),
            Some(Permission::FileView)
        );
    }

    /// 转播日志与重启都要看到推流密钥相关的状态，和转播本身同级归 node.manage
    #[test]
    fn relay_log_and_restart_are_node_manage() {
        let of = |method: Method, route: &str| required_permission(&method, route, route);
        assert_eq!(
            of(Method::GET, "/v1/relay/{id}/log"),
            Some(Permission::NodeManage)
        );
        assert_eq!(
            of(Method::POST, "/v1/relay/{id}/restart"),
            Some(Permission::NodeManage)
        );
        // 方法不对时不允许
        assert_eq!(of(Method::POST, "/v1/relay/{id}/log"), None);
        assert_eq!(of(Method::GET, "/v1/relay/{id}/restart"), None);
        for role in Role::ALL {
            assert_eq!(role.has(Permission::NodeManage), role == Role::Admin);
        }
    }

    /// `Path` 提取器会做百分号解码，编码过的日志文件名也得按日志判断
    #[test]
    fn static_route_classifies_the_decoded_file_name() {
        for raw in [
            "/static/ds%5Fupdate.log",
            "/static/%64ownload.log",
            "/static/upload%2Elog",
        ] {
            assert_eq!(
                required_permission(&Method::GET, "/static/{path}", raw),
                Some(Permission::LogView),
                "{raw}"
            );
        }
        assert_eq!(
            required_permission(&Method::GET, "/static/{path}", "/static/%E5%BD%95.flv"),
            Some(Permission::FileView)
        );
    }

    #[test]
    fn ha_pairing_is_node_manage_and_manual_handling_is_upload_submit() {
        let of = |method: Method, route: &str| required_permission(&method, route, route);
        assert_eq!(
            of(Method::GET, "/v1/fleet/ha"),
            Some(Permission::StreamerView)
        );
        assert_eq!(
            of(Method::GET, "/v1/node/ha"),
            Some(Permission::StreamerView)
        );
        assert_eq!(
            of(Method::PUT, "/v1/fleet/ha"),
            Some(Permission::NodeManage)
        );
        assert_eq!(
            of(Method::DELETE, "/v1/fleet/ha"),
            Some(Permission::NodeManage)
        );
        for route in [
            "/v1/fleet/ha/sessions/{key}/{action}",
            "/v1/node/ha/sessions/{key}/{action}",
        ] {
            assert_eq!(of(Method::POST, route), Some(Permission::UploadSubmit));
            assert_eq!(of(Method::GET, route), None);
        }
        assert_eq!(of(Method::POST, "/v1/node/ha"), None);
        for route in ["/v1/fleet/ha/candidates", "/v1/node/ha/candidates"] {
            assert_eq!(of(Method::GET, route), Some(Permission::StreamerView));
            assert_eq!(of(Method::POST, route), None);
        }
        for route in [
            "/v1/fleet/ha/join",
            "/v1/node/ha/join",
            "/v1/fleet/ha/handback/{kind}/{id}/{action}",
        ] {
            assert_eq!(of(Method::POST, route), Some(Permission::NodeManage));
            assert_eq!(of(Method::GET, route), None);
        }
    }

    /// BUG-27：reveal 与短视频写操作会回显路径/发起外部请求并落盘，只读 Viewer 不得调用。
    #[test]
    fn shortvideo_writes_and_reveal_require_recording_control() {
        let of = |method: Method, route: &str| required_permission(&method, route, route);
        assert_eq!(
            of(Method::POST, "/v1/files/reveal"),
            Some(Permission::RecordingControl)
        );
        for route in [
            "/v1/shortvideo/parse",
            "/v1/shortvideo/download",
            "/v1/shortvideo/batch",
            "/v1/shortvideo/enumerate",
            "/v1/shortvideo/tasks/{id}/cancel",
            "/v1/shortvideo/tasks/{id}/retry",
        ] {
            assert_eq!(
                of(Method::POST, route),
                Some(Permission::RecordingControl),
                "{route}"
            );
        }
        // GET 类查询仍是只读权限，不受影响。
        assert_eq!(
            of(Method::GET, "/v1/shortvideo/tasks"),
            Some(Permission::FileView)
        );
        assert_eq!(
            of(Method::GET, "/v1/shortvideo/history"),
            Some(Permission::FileView)
        );
        // Viewer 角色没有 RecordingControl，因此被排除在外。
        assert!(!Role::Viewer.has(Permission::RecordingControl));
    }

    /// 视频号捕获的证书安装落在超管独占的 ConfigEdit 上，控制与录制按既有角色矩阵分层。
    #[test]
    fn wechat_capture_routes_require_the_approved_permissions() {
        let of = |method: Method, route: &str| required_permission(&method, route, route);
        for route in ["/v1/wechat-capture/status", "/v1/wechat-capture/streams"] {
            assert_eq!(of(Method::GET, route), Some(Permission::StreamerView));
        }
        for route in [
            "/v1/wechat-capture/cert/install",
            "/v1/wechat-capture/cert/uninstall",
        ] {
            assert_eq!(of(Method::POST, route), Some(Permission::ConfigEdit));
            assert_eq!(of(Method::GET, route), None);
        }
        for route in ["/v1/wechat-capture/start", "/v1/wechat-capture/stop"] {
            assert_eq!(of(Method::POST, route), Some(Permission::RecordingControl));
        }
        assert_eq!(
            of(Method::POST, "/v1/wechat-capture/record"),
            Some(Permission::StreamerEdit)
        );
        for role in Role::ALL {
            assert_eq!(role.has(Permission::ConfigEdit), role == Role::Admin);
        }
    }

    /// `export type <name> = 'a' | 'b'` 里的字符串字面量；单行或每行一个 `| 'x'` 都行。
    fn ts_union(source: &str, name: &str) -> Vec<String> {
        let head = format!("export type {name} =");
        let start = source.find(&head).expect("前端类型定义不见了") + head.len();
        let mut lines = source[start..].lines();
        let mut union = lines.next().unwrap_or_default().to_string();
        for line in lines {
            if !line.trim_start().starts_with('|') {
                break;
            }
            union.push_str(line);
        }
        union
            .split('|')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| {
                item.strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
                    .unwrap_or_else(|| panic!("{name} 里有非字符串字面量：{item}"))
                    .to_string()
            })
            .collect()
    }

    fn serde_names<T: Serialize>(items: impl IntoIterator<Item = T>) -> Vec<String> {
        items
            .into_iter()
            .map(|item| {
                serde_json::to_value(item)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// 前端 `app/lib/use-me.ts` 手写了权限点与角色的字符串联合类型，两边必须一一对应：
    /// 少了前端就判断不到新权限点，多了就是前端在判断一个后端从不下发的权限。
    #[test]
    fn names_match_the_frontend_contract() {
        let source = include_str!("../../../../../app/lib/use-me.ts");
        let mut frontend = ts_union(source, "Permission");
        let mut backend = serde_names(Permission::ALL.iter().copied());
        frontend.sort();
        backend.sort();
        assert_eq!(frontend, backend, "use-me.ts 的 Permission 与后端不一致");

        let mut frontend = ts_union(source, "Role");
        let mut backend = serde_names(Role::ALL);
        frontend.sort();
        backend.sort();
        assert_eq!(frontend, backend, "use-me.ts 的 Role 与后端不一致");
    }
}
