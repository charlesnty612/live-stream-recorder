/**
 * 录制设置页表单下拉的纯配置常量。
 * 从 SettingsView.vue 抽出，只有 label/value，不含逻辑或响应式状态。
 *
 * 注意：value 是与引擎/配置交换的标识符，不得改动；label 为用户可见显示文本。
 */

export const downloaderOptions = [
  { label: '外部转码工具（需本机自行安装）', value: 'ffmpeg' },
  { label: '内置下载器（边录边传，推荐）', value: 'stream-gears' },
  { label: '外部流下载工具（需本机自行安装）', value: 'streamlink' },
  { label: '内置下载器（同步模式）', value: 'sync-downloader' },
  { label: '内置下载器（落盘录制）', value: 'mesio' },
]

export const qualityOptions = [
  { label: '原画 origin', value: 'origin' },
  { label: '超清 uhd', value: 'uhd' },
  { label: '高清 hd', value: 'hd' },
  { label: '标清 sd', value: 'sd' },
  { label: '流畅 ld', value: 'ld' },
]

export const protocolOptions = [
  { label: 'FLV（推荐）', value: 'flv' },
  { label: 'HLS', value: 'hls' },
]

export const modeOptions = [
  { label: 'Sidecar（内置引擎）', value: 'sidecar' },
  { label: '外部常驻服务 / 远端实例', value: 'remote' },
]
