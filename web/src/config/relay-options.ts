/**
 * 直播转播表单的纯配置常量。
 * 从 RelayView.vue 抽出，供表单选项与模板复用；不含任何响应式状态或业务逻辑。
 */

/** 与后端 create/update 的校验一致：一个任务最多 8 路目标。 */
export const MAX_TARGETS = 8
/** 后端 clamp 的合法区间；UI 只在窄范围内取值，越界时提示而不是静默改写。 */
export const TRANSCODE_BOUNDS = {
  height: { min: 144, max: 4320 },
  bitrate_kbps: { min: 100, max: 50_000 },
  fps: { min: 5, max: 120 },
} as const

export const platforms = [
  {
    value: 'video',
    label: '微信视频号',
    hint: '微信「视频号助手」→ 直播管理 → 推流地址 / 推流码，拼成 rtmp://…/streamkey',
    placeholder: 'rtmp://push.weixin.qq.com/live/xxxxxx',
  },
  {
    value: 'douyin',
    label: '抖音',
    hint: '「抖音直播伴侣」→ 设置 → 推流；地址每次开播都会刷新',
    placeholder: 'rtmp://push-douyin-pub.douyinstatic.com/live/xxxxxx',
  },
  {
    value: 'kuaishou',
    label: '快手',
    hint: '「快手直播伴侣」→ 推流设置，复制服务器地址与推流码拼成完整地址',
    placeholder: 'rtmp://rtmp-push.kuaishou.com/live/xxxxxx',
  },
  {
    value: 'custom',
    label: '自定义 / 其他 RTMP',
    hint: '支持任何接受 RTMP 推流的服务，例如自建 SRS、B站直播姬、虎牙开播工具',
    placeholder: 'rtmp://your-server/live/streamkey',
  },
]

export const sourceModeOptions = [
  { label: '跟随录制', value: 'follow_recording', hint: '直播间开播并开始录制后推送' },
  { label: '独立拉流', value: 'standalone', hint: '不录制也推送，自己解析直播直链' },
]

export const videoModeOptions = [
  { label: '原样转发', value: 'copy', hint: '不重新编码，最省 CPU' },
  { label: '转码兼容', value: 'transcode', hint: '源是 H.265 或目标平台不接受时选它，吃 CPU' },
]

export const audioModeOptions = [
  { label: '跟随源', value: 'inherit', hint: '沿用源流的音频' },
  { label: '补静音', value: 'silent', hint: '源没有声音导致推流失败时选它' },
]

export const heightOptions = [
  { label: '720p', value: 720 },
  { label: '1080p', value: 1080 },
  { label: '1440p', value: 1440 },
  { label: '2160p', value: 2160 },
]

export const fpsOptions = [
  { label: '25', value: 25 },
  { label: '30', value: 30 },
  { label: '60', value: 60 },
]
