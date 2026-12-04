export interface Me {
  auth_enabled: boolean
  fleet_controller: boolean
  id: number
  permissions: string[]
  role: 'admin' | 'helper' | 'viewer' | string
  username: string
}

export interface LivePreviewInfo {
  available: boolean
  format: 'flv' | 'mpegts' | 'fmp4' | null
  codecs: string | null
  reason: string | null
  danmaku: boolean
  subscribers?: number
  max_subscribers?: number
}

/**
 * 开播探测失败状态。与「未开播」并列的第三种状态：表示这一轮**没查到**，
 * 既不能据此判定下播，也不该让房间看起来只是在等开播。
 */
export interface ProbeStatus {
  /** 连续查询失败次数（任意一次成功即清零） */
  failures: number
  /** capability_unavailable（平台能力受限） / transient（网络或接口异常） */
  kind: 'capability_unavailable' | 'transient' | string
  /** 平台能力代号，如 needs_signature / needs_local_client */
  capability: string
  /** 用户可读原因 */
  message: string
  /** 可执行的下一步；能力不受限时可能为 null */
  hint: string | null
  /** 最近一次失败的时间（Unix 毫秒） */
  since_ms: number
  /** 按退避倍率计算的下一次探测等待秒数 */
  retry_in_secs: number
}

/** 平台能力声明：这个平台能不能匿名检测/录制任意公开直播间 */
export interface PlatformCapability {
  /** 插件名，与后端能力判定同一个键 */
  platform: string
  /** anonymous_public / needs_own_cookie_for_hd / needs_signature / needs_local_client / unknown */
  capability: string
  /** 用户可读的能力说明 */
  detail: string
  /** 为 true 时新增后一定会显示「查询失败」 */
  blocks_probe: boolean
}

export interface LiveStreamer {
  id: number
  url: string
  remark: string
  filename_prefix: string | null
  time_range: string | null
  upload_streamers_id: number | null
  format: string | null
  override: Record<string, unknown> | null
  status: string
  upload_status: string
  /** 查询失败详情；上次探测成功时不出现 */
  probe?: ProbeStatus | null
  /** 这个房间实际生效的开播检测间隔（秒）：房间覆写优先，否则全局设置 */
  check_interval_secs: number
  live_bytes_per_sec: number | null
  live_streamer_name: string | null
  live_cover_url: string | null
  live_avatar_url: string | null
  preview: LivePreviewInfo | null
  session_id: number | null
  /** 本场开始录制时间（Unix 毫秒）；未录制或还没开写分段时为 null */
  session_started_at: number | null
  marker_count: number | null
}

export interface StreamerInfo {
  id: number
  name: string
  url: string
  title: string
  date: number
  live_cover_path: string
  has_timeline?: boolean
}

export interface Overview {
  total: number
  recording: number
  pending: number
  uploading: number
  /** 连续查询失败的房间数（既不录制也不算未开播） */
  probe_failed: number
  streamers: number[]
  infos: StreamerInfo[]
  version: string
}

export interface SessionSummary {
  id: number
  kind: string
  source_session_ids: number[]
  group_session_id: number | null
  streamer_id: number | null
  streamer_name: string
  title: string
  /** Unix 毫秒 */
  started_at: number
  /** Unix 毫秒，进行中为 null */
  ended_at: number | null
  retain_until: number | null
  recording: boolean
  duration_ms: number
  segment_count: number
  bytes: number
}

export interface SessionPage {
  items: SessionSummary[]
  total: number
  page: number
  page_size: number
}

export interface SegmentView {
  id: number
  source_session_id: number
  container: string
  /** recording / finished / missing / deleted / pending_delete */
  state: string
  start_ms: number
  end_ms: number | null
  bytes: number | null
  gap_before_ms: number
  file_name: string
  has_danmaku: boolean
}

export interface SessionGap {
  from_ms: number
  to_ms: number
}

export interface SessionDetail extends SessionSummary {
  segments: SegmentView[]
  gaps: SessionGap[]
  members: unknown[]
}

export interface AppConfig {
  checker_sleep?: number
  delay?: number
  file_size?: number
  segment_time?: string | null
  filename_prefix?: string | null
  downloader?: string | null
  threads?: number
  pool1_size?: number
  pool2_size?: number
  sync_save_dir?: string | null
  ffmpeg_path?: string | null
  retention_hours?: number
  min_free_space?: number | null
  live_merge_minutes?: number
  event_loop_interval?: number
  filtering_threshold?: number
  douyin_quality?: string | null
  douyin_protocol?: string | null
  douyin_true_origin?: boolean | null
  douyin_double_screen?: boolean | null
  douyin_danmaku?: boolean | null
  kuaishou_cookie?: string | null
  lines?: string | null
  [key: string]: unknown
}

export interface NewStreamer {
  url: string
  remark: string
  filename_prefix?: string | null
  format?: string | null
  time_range?: string | null
  override?: Record<string, unknown> | null
}
