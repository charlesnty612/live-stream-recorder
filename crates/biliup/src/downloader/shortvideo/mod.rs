//! 抖音作品备份：单条视频 / 图集 / 音频的解析与下载。
//!
//! 只使用抖音 Web 端公开接口与平台返回的播放地址，不做水印移除或 DRM 绕过。
//! 解析与下载分层，便于服务端任务队列和后续批量功能复用。

pub mod douyin;
pub mod download;

pub use douyin::{
    DouyinShortVideo, MediaKind, ParsedDetail, ParsedView, QualityChoice, QualityView,
};
pub use download::{author_dir, download_asset, extension_from, safe_component};
