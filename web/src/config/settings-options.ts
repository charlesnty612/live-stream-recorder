/**
 * 录制设置页表单下拉的纯配置常量。
 * 从 SettingsView.vue 抽出，只有 label/value，不含逻辑或响应式状态。
 */

export const downloaderOptions = [
  { label: 'FFmpeg', value: 'ffmpeg' },
  { label: 'Stream Gears（推荐，边录边传）', value: 'stream-gears' },
  { label: 'Streamlink', value: 'streamlink' },
  { label: '同步下载器 sync-downloader', value: 'sync-downloader' },
  { label: 'Mesio', value: 'mesio' },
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
