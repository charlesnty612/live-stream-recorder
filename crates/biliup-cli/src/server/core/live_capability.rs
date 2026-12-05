//! 平台「开播探测能力」声明、探测失败分类与失败退避。
//!
//! 监控循环对每个房间做一次 `check_stream`。失败有两种性质，界面上必须分得开：
//!
//! * **能力不可用**——平台侧的风控签名生成已按合规移除（抖音 `sign_query`）、
//!   或者只能拉本机客户端可见的流（视频号）。这类失败重试一万次也不会成功，
//!   用户需要看到「为什么」和「怎么办」，而不是一直显示「未开播」。
//! * **瞬时失败**——网络抖动、平台接口 5xx、探测超时。重试有意义，但要退避，
//!   否则一个挂掉的接口会被按检测间隔无限打。
//!
//! 本模块只做「判定与描述」，不发请求、不改状态：探测结果由 `Monitor` 写进
//! `Worker`，再由列表接口原样暴露给界面。
//!
//! 合规约束：这里**不生成任何签名/指纹**，能力不可用时如实报错。

use serde::Serialize;
use std::time::Duration;

/// 退避倍率上限：连续失败再多也只退到 `event_loop_interval × 8`。
///
/// 有上限是硬要求：能力不可用的平台会在监控里长期失败，退避不能无界增长到「再也不探测」
/// ——用户授权/配置改好后应当能在可接受的时间内自己恢复。
pub const MAX_BACKOFF_MULTIPLIER: u32 = 8;

/// 平台探测能力。
///
/// 只有**匿名能取到任意公开直播间**的平台才能「添加别人的直播间」。这条结论来自各平台
/// 插件的实际实现，不是产品策略：
///
/// | 能力 | 平台 | 含义 |
/// | --- | --- | --- |
/// | [`Self::AnonymousPublic`] | 虎牙 / CC / 快手 / YouTube / Twitch / YY / 奇秀 / TwitCasting | 匿名即可检测与录制任意公开直播间 |
/// | [`Self::NeedsOwnCookieForHd`] | B 站 / 斗鱼 | 匿名可用；本账号 Cookie 只影响清晰度（不配也能录，只是清晰度受限） |
/// | [`Self::NeedsSignature`] | 抖音 | 探测需要平台风控签名，签名生成已按合规移除 ⇒ 探测必然失败 |
/// | [`Self::NeedsLocalClient`] | 视频号 | 只能拉本机微信客户端可见的流，拿不到与自己无关的直播间 |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveCapability {
    /// 匿名即可取任意公开直播间，与「是不是自己的直播间」无关
    AnonymousPublic,
    /// 匿名可用；本账号 Cookie 只用于提升清晰度
    NeedsOwnCookieForHd,
    /// 探测需要平台风控签名，而签名生成已按合规移除（当前不可用）
    NeedsSignature,
    /// 只能拉本机客户端可见的流
    NeedsLocalClient,
    /// 未登记的平台：按「匿名公开」处理，失败时按瞬时错误退避
    Unknown,
}

impl LiveCapability {
    /// 稳定的机器可读代号，出现在接口里，改动要谨慎。
    pub fn code(self) -> &'static str {
        match self {
            Self::AnonymousPublic => "anonymous_public",
            Self::NeedsOwnCookieForHd => "needs_own_cookie_for_hd",
            Self::NeedsSignature => "needs_signature",
            Self::NeedsLocalClient => "needs_local_client",
            Self::Unknown => "unknown",
        }
    }

    /// 这一能力下「探测」是否必然失败——不需要发请求就能判定。
    pub fn blocks_probe(self) -> bool {
        matches!(self, Self::NeedsSignature)
    }

    /// 给用户看的一句解释：为什么这个平台的表现和别的平台不一样。
    pub fn detail(self) -> &'static str {
        match self {
            Self::AnonymousPublic => "匿名即可检测并录制任意公开直播间，不需要登录",
            Self::NeedsOwnCookieForHd => "匿名即可检测并录制；填写本账号 Cookie 可提升录制清晰度",
            Self::NeedsSignature => {
                "探测需要平台风控签名，本地签名生成已按合规移除；当前没有合法公开替代链，因此无法探测该平台"
            }
            Self::NeedsLocalClient => "只能录制本机微信客户端可见的流；无法录制与自己无关的直播间",
            Self::Unknown => "未登记的平台，按匿名公开处理",
        }
    }
}

/// 按插件名（`LivePlugin::name()`）判定平台能力。
///
/// 用插件名而不是 URL：URL 是用户输入，伪造域名不该改变能力判定。
/// 插件名首字母大写（`Bilibili` / `WechatChannels`），这里统一按小写比对，
/// 避免大小写差异把平台判成 Unknown。
pub fn capability_of(platform: &str) -> LiveCapability {
    match platform.to_ascii_lowercase().as_str() {
        // 匿名可用，本账号 Cookie 只影响清晰度（P1 合规核实结论）
        "bilibili" | "douyu" => LiveCapability::NeedsOwnCookieForHd,
        // 本地风控签名(ABogus)/指纹生成已移除，`sign_query` 直接报能力不可用
        "douyin" => LiveCapability::NeedsSignature,
        // 视频号：只有本机微信客户端可见的流
        "wechatchannels" | "wechat_channels" | "wxchannel" => LiveCapability::NeedsLocalClient,
        // `builtin_plugins()` 里匿名即可检测/录制任意公开直播间的平台
        "acfun" | "afreecatv" | "bigo" | "cc" | "huya" | "inke" | "kilakila" | "kuaishou"
        | "missevan" | "niconico" | "picarto" | "sixroom" | "ttinglive" | "twitcasting"
        | "twitchvideos" | "twitch" | "youtube" | "yy" | "zaichang" => {
            LiveCapability::AnonymousPublic
        }
        // `General` 是未知站点的兜底插件：真实能力取决于 yt-dlp / streamlink 解析到的站点
        _ => LiveCapability::Unknown,
    }
}

/// 一次开播探测失败的性质。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFaultKind {
    /// 平台能力不可用：重试不会成功，需要用户换方案
    CapabilityUnavailable,
    /// 瞬时失败：网络/超时/平台接口异常，重试有意义
    Transient,
}

impl ProbeFaultKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::CapabilityUnavailable => "capability_unavailable",
            Self::Transient => "transient",
        }
    }
}

/// 探测失败的完整描述：性质 + 用户可见原因 + 可执行建议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeFault {
    pub kind: ProbeFaultKind,
    pub capability: LiveCapability,
    /// 用户可见的一句话（不含 token / cookie 等敏感值）
    pub message: String,
    /// 可执行的下一步；能力可用时通常为 `None`
    pub hint: Option<String>,
}

impl ProbeFault {
    /// 把 `check_stream` 的错误转成用户能看懂的状态。
    ///
    /// 判定顺序很重要：先看平台能力（不需要读错误文本就能确定必然失败），再看错误文本里的
    /// 「能力不可用」标记（其它平台将来若也按同样口径报错，这里自动归类），最后按瞬时失败处理。
    pub fn classify(platform: &str, error: &str) -> Self {
        let capability = capability_of(platform);
        let hint = match capability {
            LiveCapability::NeedsSignature => Some(
                "改用受支持的平台（B 站 / 斗鱼 / 虎牙 / 快手 / CC / YouTube 等），                 或按平台官方授权链路接入后再添加该直播间",
            ),
            LiveCapability::NeedsLocalClient => {
                Some("用「本机抓流」方式添加本机微信客户端正在看的直播，而不是粘贴直播间地址")
            }
            _ => None,
        };
        if capability.blocks_probe() || error.contains("能力不可用") {
            return Self {
                kind: ProbeFaultKind::CapabilityUnavailable,
                capability,
                message: format!(
                    "{}：{}（平台返回：{}）",
                    platform_label(platform),
                    capability.detail(),
                    error
                ),
                hint: hint.map(str::to_owned),
            };
        }
        Self {
            kind: ProbeFaultKind::Transient,
            capability,
            message: format!("{}查询失败：{error}", platform_label(platform)),
            hint: Some("网络或平台接口异常，正在按退避间隔重试；查询失败不会被当作下播".to_owned()),
        }
    }

    pub fn is_capability_unavailable(&self) -> bool {
        self.kind == ProbeFaultKind::CapabilityUnavailable
    }
}

fn platform_label(platform: &str) -> &str {
    match platform {
        // 插件名（首字母大写）与用户可见名称的映射；未登记的原样返回
        "Bilibili" => "哔哩哔哩",
        "Douyu" => "斗鱼直播",
        "Huya" => "虎牙直播",
        "Douyin" => "抖音直播",
        "Kuaishou" => "快手直播",
        "Youtube" => "YouTube",
        "Twitch" => "Twitch",
        "CC" => "CC 直播",
        "WechatChannels" => "微信视频号",
        other => other,
    }
}

/// 连续失败 `failures` 次后，相对 `event_loop_interval` 的退避倍率：1x → 2x → 4x → 8x 封顶。
///
/// `failures == 0`（从没失败）按 1x 处理，方便调用方无条件套用。
pub fn backoff_multiplier(failures: u32) -> u32 {
    if failures == 0 {
        return 1;
    }
    // 2^(failures-1)：1 次失败 1x、2 次 2x、3 次 4x、4 次及以后封顶 8x。
    // 位移上限由上限倍率的 log2 决定，改 MAX_BACKOFF_MULTIPLIER 时这里自动跟随。
    let max_shift = MAX_BACKOFF_MULTIPLIER.ilog2();
    let shift = (failures - 1).min(max_shift);
    1u32 << shift
}

/// 连续失败后下一轮探测前应等待的时长。
pub fn probe_wait(interval_secs: u64, failures: u32) -> Duration {
    Duration::from_secs(
        interval_secs
            .max(1)
            .saturating_mul(backoff_multiplier(failures) as u64),
    )
}

/// 列表接口暴露的「查询失败」状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeStatusView {
    /// 连续查询失败次数（任意一次成功——开播或未开播——都清零）
    pub failures: u32,
    /// `capability_unavailable` / `transient`
    pub kind: &'static str,
    /// 平台能力代号，见 [`LiveCapability::code`]
    pub capability: &'static str,
    /// 用户可见原因
    pub message: String,
    /// 可执行的下一步
    pub hint: Option<String>,
    /// 首次/最近一次失败的时间（Unix 毫秒）
    pub since_ms: i64,
    /// 按当前退避倍率计算的下一次探测等待秒数
    pub retry_in_secs: u64,
}

impl ProbeStatusView {
    pub fn new(failures: u32, fault: &ProbeFault, since_ms: i64, interval_secs: u64) -> Self {
        Self {
            failures,
            kind: fault.kind.code(),
            capability: fault.capability.code(),
            message: fault.message.clone(),
            hint: fault.hint.clone(),
            since_ms,
            retry_in_secs: probe_wait(interval_secs, failures).as_secs(),
        }
    }
}

/// 一台机器上「已注册平台」的能力声明，供界面在新增直播间时提前提示，
/// 而不是让用户先添加、再看到一个「查询失败」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlatformCapabilityView {
    /// 插件名（`LivePlugin::name()`），与后端能力判定用的是同一个键
    pub platform: String,
    /// 能力代号，见 [`LiveCapability::code`]
    pub capability: &'static str,
    /// 用户可读的能力说明
    pub detail: &'static str,
    /// 探测是否必然失败（为 true 时新增后一定会显示「查询失败」）
    pub blocks_probe: bool,
}

/// 本二进制注册的全部平台插件的能力声明。
///
/// 直接走 `builtin_plugins()` 枚举，新增平台时不会漏登记（漏了就是 Unknown，
/// 有测试看着）。
pub fn declared_platforms() -> Vec<PlatformCapabilityView> {
    biliup::downloader::live::builtin_plugins()
        .into_iter()
        .map(|plugin| {
            let capability = capability_of(plugin.name());
            PlatformCapabilityView {
                platform: plugin.name().to_owned(),
                capability: capability.code(),
                detail: capability.detail(),
                blocks_probe: capability.blocks_probe(),
            }
        })
        .collect()
}

/// 列表接口里「查询失败」用哪个 status 值。与 `OutOfSchedule`/`TitleExcluded`
/// 一样是覆盖在 `WorkerStatus` 之上的解释性状态，不影响监控循环的控制流。
pub const PROBE_FAILED_STATUS: &str = "ProbeFailed";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_plugin_declares_a_capability() {
        // 与 `biliup::downloader::live::builtin_plugins()` 的插件名逐个对齐：
        // 漏登记会落到 Unknown，新平台上线时这条断言会逼着补能力声明。
        for platform in [
            "Acfun",
            "AfreecaTV",
            "Bigo",
            "Bilibili",
            "CC",
            "Douyin",
            "Douyu",
            "Huya",
            "Inke",
            "Kilakila",
            "Kuaishou",
            "Missevan",
            "Niconico",
            "Picarto",
            "SixRoom",
            "TTingLive",
            "TwitCasting",
            "TwitchVideos",
            "Twitch",
            "Youtube",
            "YY",
            "Zaichang",
            "WechatChannels",
        ] {
            assert_ne!(
                capability_of(platform),
                LiveCapability::Unknown,
                "{platform} 未登记能力"
            );
        }
        // 生产实参形状：抖音插件名首字母大写
        assert_eq!(capability_of("Douyin"), LiveCapability::NeedsSignature);
        assert!(capability_of("Douyin").blocks_probe());
        assert_eq!(
            capability_of("WechatChannels"),
            LiveCapability::NeedsLocalClient
        );
        assert_eq!(
            capability_of("Bilibili"),
            LiveCapability::NeedsOwnCookieForHd
        );
        // 匿名能取任意公开直播间的平台不能被判定成「探测必然失败」
        for platform in ["Bilibili", "Douyu", "Huya", "Kuaishou", "Youtube", "CC"] {
            assert!(!capability_of(platform).blocks_probe(), "{platform}");
        }
        // 兜底插件能力未知，但不因此阻塞探测
        assert_eq!(capability_of("General"), LiveCapability::Unknown);
        assert!(!capability_of("General").blocks_probe());
    }

    #[test]
    fn capability_codes_are_stable_and_unique() {
        let codes = [
            LiveCapability::AnonymousPublic,
            LiveCapability::NeedsOwnCookieForHd,
            LiveCapability::NeedsSignature,
            LiveCapability::NeedsLocalClient,
            LiveCapability::Unknown,
        ]
        .map(LiveCapability::code);
        let unique: std::collections::HashSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), codes.len(), "能力代号必须唯一：{codes:?}");
    }

    #[test]
    fn capability_unavailable_errors_carry_a_hint() {
        // 生产实参形状：douyin.rs 的 sign_query 错误文本
        let fault = ProbeFault::classify(
            "Douyin",
            "抖音解析能力不可用：本地风控签名(ABogus)与随机指纹生成已因合规移除；             当前无合法公开/授权替代链，不能伪造请求成功。请配置官方授权凭证或改用受支持平台。",
        );
        assert_eq!(fault.kind, ProbeFaultKind::CapabilityUnavailable);
        assert!(fault.is_capability_unavailable());
        assert!(fault.message.contains("抖音直播"), "{}", fault.message);
        assert!(fault.message.contains("能力不可用"), "{}", fault.message);
        let hint = fault.hint.expect("能力不可用必须给出可执行建议");
        assert!(hint.contains("B 站"), "{hint}");
        // 不得把伪造签名之类的东西写进用户可见文案
        assert!(!fault.message.contains("a_bogus"), "{}", fault.message);
    }

    #[test]
    fn other_platforms_reporting_capability_unavailable_are_classified_too() {
        // 平台能力表没登记、但插件明确报「能力不可用」时同样归类为能力不可用，
        // 而不是被当成瞬时错误无限重试。
        let fault = ProbeFault::classify("some_new_platform", "解析能力不可用：缺少授权");
        assert_eq!(fault.kind, ProbeFaultKind::CapabilityUnavailable);
        assert_eq!(fault.capability, LiveCapability::Unknown);
    }

    #[test]
    fn network_errors_are_transient_and_never_claim_offline() {
        let fault = ProbeFault::classify("Bilibili", "error sending request for url (...)");
        assert_eq!(fault.kind, ProbeFaultKind::Transient);
        assert!(!fault.is_capability_unavailable());
        assert!(fault.message.contains("查询失败"), "{}", fault.message);
        // 文案不得把失败说成下播
        assert!(!fault.message.contains("下播"), "{}", fault.message);
        let hint = fault.hint.expect("瞬时失败要说明会自动重试");
        assert!(hint.contains("重试"), "{hint}");
    }

    #[test]
    fn backoff_doubles_until_the_cap_and_never_grows_beyond_it() {
        assert_eq!(backoff_multiplier(0), 1);
        assert_eq!(backoff_multiplier(1), 1);
        assert_eq!(backoff_multiplier(2), 2);
        assert_eq!(backoff_multiplier(3), 4);
        assert_eq!(backoff_multiplier(4), 8);
        for failures in [4, 5, 10, 100, u32::MAX] {
            assert_eq!(
                backoff_multiplier(failures),
                MAX_BACKOFF_MULTIPLIER,
                "连续失败 {failures} 次不能超过上限"
            );
        }
        assert_eq!(probe_wait(30, 0), Duration::from_secs(30));
        assert_eq!(probe_wait(30, 2), Duration::from_secs(60));
        assert_eq!(probe_wait(30, 9), Duration::from_secs(240));
    }

    #[test]
    fn probe_wait_never_collapses_to_zero_interval() {
        // event_loop_interval 被配成 0 时不退化成忙轮询
        assert_eq!(probe_wait(0, 0), Duration::from_secs(1));
        assert_eq!(probe_wait(0, 4), Duration::from_secs(8));
    }

    #[test]
    fn status_view_exposes_failures_and_the_next_retry_window() {
        let fault = ProbeFault::classify("Douyin", "抖音解析能力不可用：...");
        let view = ProbeStatusView::new(3, &fault, 1_700_000_000_000, 30);
        assert_eq!(view.failures, 3);
        assert_eq!(view.kind, "capability_unavailable");
        assert_eq!(view.capability, "needs_signature");
        assert_eq!(view.retry_in_secs, 120);
        assert_eq!(view.since_ms, 1_700_000_000_000);
        assert!(view.hint.is_some());
    }
}
