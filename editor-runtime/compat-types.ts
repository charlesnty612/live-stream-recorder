// Type-only compatibility layer for the standalone editor runtime.
// Extracted from the removed Next.js frontend modules (app/lib/renders.ts, sessions.ts, markers.ts).
// These are API response shapes shared with the Rust backend; no runtime code is retained.

export type EffectType = 'mosaic' | 'blur' | 'smooth_blur' | 'solid' | 'image'

export interface DanmakuSettings {
  enabled: boolean; font: string; font_size: number; opacity: number; outline: number
  scroll_seconds: number; display_area: number; density: number; offset_ms: number
  segment_offsets: Record<string, number>
}

export interface MaskRegion {
  id: string; effect_type: EffectType; x: number; y: number; width: number; height: number
  strength: number; color: string; opacity: number; asset_id: number | null; lock_aspect: boolean
  intervals: { from_ms: number; to_ms: number }[]
}

export interface SessionSummary {
  id: number
  kind?: 'source' | 'group'
  source_session_ids?: number[]
  group_session_id?: number | null
  streamer_id: number | null
  streamer_name: string
  title: string
  started_at: number
  ended_at: number | null
  retain_until: number | null
  recording: boolean
  duration_ms: number
  segment_count: number
  bytes: number
}

export type SegmentState = 'recording' | 'finished' | 'missing' | 'deleted' | 'pending_delete'

export interface SegmentView {
  id: number
  source_session_id?: number
  container: 'flv' | 'ts' | 'mp4' | 'mkv'
  state: SegmentState
  start_ms: number
  end_ms: number | null
  bytes: number | null
  gap_before_ms: number
  file_name: string
  has_danmaku: boolean
}

export interface Gap { from_ms: number; to_ms: number }

export interface SessionMember {
  source_session_id: number
  offset_ms: number
  started_at: number
  ended_at: number | null
  title: string
  duration_ms: number
  gap_before_ms: number
}

export interface SessionDetail extends SessionSummary {
  segments: SegmentView[]
  gaps: Gap[]
  members?: SessionMember[]
}

export interface Marker {
  id: number
  session_id: number
  view_session_id?: number | null
  source_session_id?: number | null
  at_ms: number
  label: string
  color: string | null
  created_by: number | null
  created_at: number
  lookback_ms: number
  lookahead_ms: number
}
