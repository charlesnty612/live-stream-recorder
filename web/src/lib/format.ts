export function formatBytes(bytes?: number | null, digits = 1): string {
  if (!bytes || bytes <= 0) return '0 B'
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let value = bytes
  let unit = 0
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024
    unit += 1
  }
  return `${value.toFixed(unit === 0 ? 0 : digits)} ${units[unit]}`
}

export function formatRate(bytesPerSec?: number | null): string {
  if (!bytesPerSec || bytesPerSec <= 0) return '—'
  return `${formatBytes(bytesPerSec)}/s`
}

export function formatDuration(ms?: number | null): string {
  if (!ms || ms <= 0) return '—'
  const total = Math.floor(ms / 1000)
  const h = Math.floor(total / 3600)
  const m = Math.floor((total % 3600) / 60)
  const s = total % 60
  if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
  return `${m}:${String(s).padStart(2, '0')}`
}

export function formatDateTime(ms?: number | null): string {
  if (!ms) return '—'
  const d = new Date(ms)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
}

export function relativeTime(ms?: number | null): string {
  if (!ms) return ''
  const diff = Date.now() - ms
  if (diff < 60_000) return '刚刚'
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`
  return `${Math.floor(diff / 86_400_000)} 天前`
}

export function platformName(url?: string): string {
  if (!url) return '直播源'
  const lower = url.toLowerCase()
  if (lower.startsWith('wxchannel-stream://')) return '视频号'
  if (lower.includes('douyin.com')) return '抖音'
  if (lower.includes('kuaishou.com')) return '快手'
  if (lower.includes('bilibili.com') || lower.includes('b23.tv')) return '哔哩哔哩'
  if (lower.includes('huya.com')) return '虎牙'
  if (lower.includes('douyu.com')) return '斗鱼'
  if (lower.includes('youtube.com') || lower.includes('youtu.be')) return 'YouTube'
  if (lower.includes('twitch.tv')) return 'Twitch'
  if (lower.includes('cc.163.com')) return '网易 CC'
  if (lower.includes('6.cn')) return '六间房'
  if (lower.includes('shanxuanwenhua.com')) return '在场'
  try {
    return new URL(url).hostname.replace(/^www\./, '')
  } catch {
    return '直播源'
  }
}

export function platformTone(url?: string): string {
  const name = platformName(url)
  if (name === '视频号') return 'wechat'
  if (name === '抖音') return 'douyin'
  if (name === '快手') return 'kuaishou'
  if (name === '哔哩哔哩') return 'bilibili'
  if (name === '虎牙') return 'huya'
  if (name === '斗鱼') return 'douyu'
  if (name === '六间房') return 'sixroom'
  if (name === '在场') return 'zaichang'
  return 'other'
}
