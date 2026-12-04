/**
 * 自动切片批量取任务（`GET /v1/auto-clip/jobs`）的响应结构校验（见 I26）。
 *
 * 后端返回的不是预期的 `{ jobs: [...] }`（字段缺失、`jobs` 不是数组、
 * 某条缺 `session_id`）时，调用方必须当作失败走 reject 分支，而不是在成功
 * 回调里 `jobs.map` 抛 `TypeError`——那会让整条 Promise 链变成无人接的
 * rejected，同时该 chunk 的全部 waiter 永远 pending。
 * 纯函数，可直接单测。
 */

/** 批量接口里一条任务的最小形状；完整类型见 `auto-clip.ts` 的 `AutoClipJob`。 */
export interface BatchJob {
  session_id: number
  [key: string]: unknown
}

/** 校验通过返回 `jobs` 数组，否则抛一句可直接展示 / 记日志的错误。 */
export function parseJobsPayload(payload: unknown): BatchJob[] {
  if (!payload || typeof payload !== 'object') {
    throw new Error('自动切片任务响应结构异常：响应不是对象')
  }
  const jobs = (payload as { jobs?: unknown }).jobs
  if (!Array.isArray(jobs)) {
    throw new Error('自动切片任务响应结构异常：jobs 不是数组')
  }
  for (const job of jobs) {
    if (!job || typeof job !== 'object' || typeof (job as { session_id?: unknown }).session_id !== 'number') {
      throw new Error('自动切片任务响应结构异常：jobs 里有缺少 session_id 的任务')
    }
  }
  return jobs as BatchJob[]
}
